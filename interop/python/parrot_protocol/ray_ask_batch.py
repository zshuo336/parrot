# SPDX-License-Identifier: AGPL-3.0-only
"""Collect ready results from independent, gateway-admitted Ray ASK calls."""
from collections import deque
import threading

from .trace import transferred_scope
from .wire import ERR_OVERLOADED


class RayAskBatch:
    def __init__(self, size, pool, worker, ray, route_error, reply, fail):
        self.size = size
        self.pool = pool
        self.worker = worker
        self.ray = ray
        self.route_error = route_error
        self.reply = reply
        self.fail = fail
        self.queued = deque()
        self.stopped = threading.Event()

    def add(self, cid, address, path, key, payload, permit):
        self.queued.append((cid, address, path, key, payload, permit))
        if len(self.queued) == self.size:
            self.flush()

    @staticmethod
    def _discard(items):
        while items:
            items.popleft()[-1].release()

    def close(self):
        self.stopped.set()
        self._discard(self.queued)

    def flush(self):
        if not self.queued:
            return
        items, self.queued = self.queued, deque()
        try:
            task = self.pool.submit(self._run, items)
        except Exception:
            error = dict(ok=False, code=ERR_OVERLOADED, detail='gateway ASK scheduling unavailable')
            while items:
                cid, address, _, _, _, permit = items.popleft()
                self._complete((cid, address, permit), error)
            return
        except BaseException:
            self._discard(items)
            raise
        # A cancelled executor job never transferred its permits to Ray.
        task.add_done_callback(lambda future: self._discard(items) if future.cancelled() else None)

    def _complete(self, owner, result):
        cid, address, permit = owner
        try:
            self.reply(cid, address, result)
        except BaseException as error:
            self.fail(cid, address, error)
        finally:
            permit.release()

    def _submit_one(self, item, pending):
        cid, address, path, key, payload, permit = item
        if self.stopped.is_set():
            permit.release()
            return
        try:
            error = self.route_error(path)
            if error is not None:
                self._complete((cid, address, permit), error)
                return
            ref = self.worker.ask.remote(path, key, payload)
            pending[ref] = (cid, address, permit)
        except BaseException as error:
            try:
                self.fail(cid, address, error)
            finally:
                permit.release()

    def _finish_refs(self, ready, pending):
        try:
            results = self.ray.get(ready)
        except BaseException:
            # One failed Ray task can fail the list operation. Inspect the
            # original references individually without resubmitting user work.
            for ref in ready:
                owner = pending.pop(ref)
                try:
                    result = self.ray.get(ref)
                except BaseException as error:
                    try:
                        self.fail(owner[0], owner[1], error)
                    finally:
                        owner[2].release()
                else:
                    self._complete(owner, result)
        else:
            for ref, result in zip(ready, results):
                self._complete(pending.pop(ref), result)

    def _run(self, items):
        pending = {}
        # Drop submitted request bodies before waiting on slow peers or Ray.
        with transferred_scope(None):
            while items:
                self._submit_one(items.popleft(), pending)
        while pending:
            refs = list(pending)
            ready = refs
            if len(refs) > 1:
                try:
                    ready, _ = self.ray.wait(refs, num_returns=len(refs), timeout=0.001)
                    if not ready:
                        ready, _ = self.ray.wait(refs, num_returns=1)
                except Exception:
                    # A driver failure still requires a terminal disposition
                    # for every already submitted reference.
                    ready = refs
            self._finish_refs(ready, pending)
