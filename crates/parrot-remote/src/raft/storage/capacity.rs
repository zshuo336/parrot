use super::*;

pub(super) struct Capacity {
    // The sum at slot n covers exactly the first n encoded entries.
    prefix: Vec<Prefix>,
    binding: usize,
    reserved: usize,
    control: Option<fn(&[u8]) -> bool>,
    framed: bool,
}
#[derive(Default, Clone, Copy)]
pub(super) struct Prefix {
    total: usize,
    control: usize,
}
impl Capacity {
    pub(super) fn new(saved: &Saved, application: Application) -> Result<Self, RaftStorageError> {
        let longest = std::iter::once(&saved.id)
            .chain(&saved.peers)
            .max_by_key(|id| id.len());
        let binding = size(&(saved.version, &saved.cluster, &saved.id, &saved.peers))?
            + saved
                .snapshot
                .as_ref()
                .map_or(Ok(0), |snapshot| size(snapshot.as_ref()))?;
        let binding = if saved.version == 4 {
            binding + size(&saved.membership_header)? + 1
        } else {
            binding
        };
        let reserved = binding + size(&(u64::MAX, longest, &[] as &[LogEntry], u64::MAX))? + 40 - 1;
        let mut this = Self {
            prefix: vec![Prefix::default()],
            binding,
            reserved,
            framed: saved.version == 4,
            control: if saved.snapshot.is_some() && reserved + 1 + RECOVERY_BYTES > MAX_SNAPSHOT {
                application.recovery_control
            } else {
                None
            },
        };
        let sizes = this.project(0, &saved.log)?;
        this.replace(0, &sizes);
        Ok(this)
    }

    pub(super) fn project(
        &self,
        keep: usize,
        suffix: &[LogEntry],
    ) -> Result<Vec<Prefix>, RaftStorageError> {
        if keep >= self.prefix.len() || keep.saturating_add(suffix.len()) > MAX_ENTRIES {
            return Err(RaftStorageError::Capacity);
        }
        let mut total = self.prefix[keep];
        let mut sizes = Vec::with_capacity(suffix.len());
        for entry in suffix {
            if entry.cmd.len() > MAX_COMMAND {
                return Err(RaftStorageError::Capacity);
            }
            let bytes = size(entry)?;
            total.total = total
                .total
                .checked_add(bytes)
                .ok_or(RaftStorageError::Capacity)?;
            if self.is_control(&entry.cmd) {
                total.control = total.control.saturating_add(bytes).min(RECOVERY_BYTES);
            }
            if total.total > MAX_SNAPSHOT {
                return Err(RaftStorageError::Capacity);
            }
            sizes.push(total);
        }
        Ok(sizes)
    }
    pub(super) fn is_control(&self, cmd: &[u8]) -> bool {
        self.control.is_some_and(|classify| {
            super::super::membership::application_bytes(self.framed, cmd).is_some_and(classify)
        })
    }
    pub(super) fn recovering_snapshot(&self) -> bool {
        self.control.is_some()
    }
    pub(super) fn checkpoint_limit(&self) -> usize {
        MAX_SNAPSHOT
            + self
                .prefix
                .last()
                .expect("empty prefix is always present")
                .control
    }

    pub(super) fn check(
        &self,
        keep: usize,
        suffix: &[LogEntry],
        reserve: LogReserve,
        recovery: bool,
    ) -> Result<(), RaftStorageError> {
        if keep
            .saturating_add(suffix.len())
            .saturating_add(reserve.entries)
            > MAX_ENTRIES
        {
            return Err(RaftStorageError::Capacity);
        }
        let sizes = self.project(keep, suffix)?;
        self.check_size(self.reserved, keep, &sizes, reserve.bytes, recovery)
    }

    pub(super) fn check_actual(
        &self,
        node: &RaftNode,
        keep: usize,
        sizes: &[Prefix],
    ) -> Result<(), RaftStorageError> {
        let overhead = self.binding
            + size(&(
                node.current_term,
                &node.voted_for,
                &[] as &[LogEntry],
                node.commit_index,
            ))?
            + 40
            - 1;
        self.check_size(overhead, keep, sizes, 0, true)
    }

    pub(super) fn check_saved(
        &self,
        saved: &Saved,
        keep: usize,
        sizes: &[Prefix],
    ) -> Result<(), RaftStorageError> {
        let overhead =
            self.binding + size(&(saved.term, &saved.vote, &[] as &[LogEntry], saved.commit))? + 40
                - 1;
        self.check_size(overhead, keep, sizes, 0, true)
    }

    fn check_size(
        &self,
        overhead: usize,
        keep: usize,
        sizes: &[Prefix],
        reserve: usize,
        recovery: bool,
    ) -> Result<(), RaftStorageError> {
        let entries = sizes.last().copied().unwrap_or(self.prefix[keep]);
        let length = size(&((keep + sizes.len()) as u64))?;
        let used = overhead + length + entries.total;
        if used.saturating_add(reserve) <= MAX_SNAPSHOT {
            return Ok(());
        }
        // A legacy checkpoint can fill the old envelope with no log to compact.
        // Only bytes of validated maintenance entries can cross that boundary.
        if recovery
            && entries.control > 0
            && used - entries.control <= MAX_SNAPSHOT
            && used.saturating_add(reserve) <= MAX_SNAPSHOT + RECOVERY_BYTES
        {
            return Ok(());
        }
        Err(RaftStorageError::Capacity)
    }

    pub(super) fn replace(&mut self, keep: usize, sizes: &[Prefix]) {
        self.prefix.truncate(keep + 1);
        self.prefix.extend_from_slice(sizes);
    }
}

fn size(value: &impl serde::Serialize) -> Result<usize, RaftStorageError> {
    let mut counter = Counter(0);
    bincode::serde::encode_into_std_write(value, &mut counter, bincode::config::standard())
        .map_err(|_| RaftStorageError::Capacity)?;
    Ok(counter.0)
}
