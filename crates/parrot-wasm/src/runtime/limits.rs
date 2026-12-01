//! Per-store guest resource accounting. A component may contain several core
//! memories; each consumes the same linear-memory budget. Wasmtime/host metadata
//! and compiled code are outside this budget.

use super::ComponentError;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use wasmtime::ResourceLimiter;

/// Shared admission for guest linear-memory bytes across live stores.
#[derive(Clone, Debug)]
pub struct LinearMemoryBudget(Arc<Budget>);

#[derive(Debug)]
struct Budget {
    limit: usize,
    used: AtomicUsize,
}

impl LinearMemoryBudget {
    pub fn new(limit_bytes: usize) -> Result<Self, ComponentError> {
        if limit_bytes == 0 {
            return Err(ComponentError::InvalidConfig(
                "linear memory budget must be positive".into(),
            ));
        }
        Ok(Self(Arc::new(Budget {
            limit: limit_bytes,
            used: AtomicUsize::new(0),
        })))
    }

    pub fn limit_bytes(&self) -> usize {
        self.0.limit
    }
    pub fn used_bytes(&self) -> usize {
        self.0.used.load(Ordering::Relaxed)
    }

    fn reserve(&self, bytes: usize) -> bool {
        self.0
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|&total| total <= self.0.limit)
            })
            .is_ok()
    }

    fn release(&self, bytes: usize) {
        self.0.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

impl Default for LinearMemoryBudget {
    fn default() -> Self {
        Self::new(512 * 1024 * 1024).expect("positive default memory budget")
    }
}

pub(super) const MAX_CORE_INSTANCES: usize = 64;
pub(super) const MAX_MEMORIES: usize = 64;
pub(super) const MAX_TABLES: usize = 64;
pub(super) const MAX_TABLE_ELEMENTS: usize = 65_536;

#[derive(Debug)]
pub(super) struct GuestLimits {
    pub(super) budget: LinearMemoryBudget,
    memory_limit: usize,
    memory_bytes: usize,
    table_elements: usize,
    pending_memory: usize,
    pending_table: usize,
}

impl GuestLimits {
    pub(super) fn new(memory_limit: usize, budget: LinearMemoryBudget) -> Self {
        Self {
            budget,
            memory_limit,
            memory_bytes: 0,
            table_elements: 0,
            pending_memory: 0,
            pending_table: 0,
        }
    }
}

impl Drop for GuestLimits {
    fn drop(&mut self) {
        self.budget.release(self.memory_bytes);
    }
}

impl ResourceLimiter for GuestLimits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.pending_memory = 0;
        let Some(delta) = desired.checked_sub(current) else {
            return Ok(false);
        };
        let Some(total) = self.memory_bytes.checked_add(delta) else {
            return Ok(false);
        };
        if total > self.memory_limit
            || maximum.is_some_and(|m| desired > m)
            || !self.budget.reserve(delta)
        {
            return Ok(false);
        }
        // Store operations are serial. On success this reservation becomes the
        // live allocation; if Wasmtime cannot allocate, its failure callback
        // rolls back this exact reservation before another growth is attempted.
        self.memory_bytes = total;
        self.pending_memory = delta;
        Ok(true)
    }

    fn memory_grow_failed(&mut self, _error: wasmtime::Error) -> wasmtime::Result<()> {
        let failed = std::mem::take(&mut self.pending_memory);
        self.memory_bytes -= failed;
        self.budget.release(failed);
        Ok(())
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.pending_table = 0;
        let Some(delta) = desired.checked_sub(current) else {
            return Ok(false);
        };
        let Some(total) = self.table_elements.checked_add(delta) else {
            return Ok(false);
        };
        if total > MAX_TABLE_ELEMENTS || maximum.is_some_and(|m| desired > m) {
            return Ok(false);
        }
        self.table_elements = total;
        self.pending_table = delta;
        Ok(true)
    }

    fn table_grow_failed(&mut self, _error: wasmtime::Error) -> wasmtime::Result<()> {
        self.table_elements -= std::mem::take(&mut self.pending_table);
        Ok(())
    }

    fn instances(&self) -> usize {
        MAX_CORE_INSTANCES
    }
    fn memories(&self) -> usize {
        MAX_MEMORIES
    }
    fn tables(&self) -> usize {
        MAX_TABLES
    }
}
