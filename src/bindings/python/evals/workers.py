"""Process isolation for the same admitted trials used by in-process hosts."""

import json
import sys
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from threading import Event
from time import monotonic

from . import Worker
from .evidence import resource_metrics, write_json


@dataclass(frozen=True)
class ProcessExecutor:
    module: str
    options: dict
    workers: int = 1

    def run(self, folder, identity, seconds, cancel):
        request = folder / "request.json"
        write_json(
            request,
            {
                "host": self.options,
                "identity": identity,
                "folder": str(folder.resolve()),
            },
        )
        started = monotonic()
        child = Worker(
            sys.executable,
            ["-m", self.module, "--worker", str(request)],
            folder / "worker.log",
            seconds,
        )
        try:
            while not cancel.is_set():
                code = child.poll()
                if code is not None:
                    receipt = folder / "result.json"
                    if code == 0 and receipt.is_file():
                        return json.loads(receipt.read_text(encoding="utf8"))
                    why = "worker_error"
                    break
                cancel.wait(0.025)
            else:
                why = "cancelled"
        except TimeoutError:
            why = "hard_wall_time"
        finally:
            child.cancel()
        elapsed = monotonic() - started
        result = {
            **identity,
            "status": "error" if why == "worker_error" else "incomplete",
            "termination": why,
            "passed": False,
            "variant_exercised": False,
            "metrics": resource_metrics(folder, elapsed),
            "grading_metrics": resource_metrics(folder / "grading", 0),
        }
        write_json(folder / "termination.json", result)
        return result


def dispatch(tasks, run, executor):
    cancel = Event()
    if executor is None:
        for task in tasks:
            yield run(task, cancel)
        return
    if executor.workers < 1:
        raise ValueError("workers must be positive")
    pool = ThreadPoolExecutor(max_workers=executor.workers)

    def guarded(task):
        if cancel.is_set():
            return None
        try:
            return run(task, cancel)
        except BaseException:
            cancel.set()
            raise

    try:
        pending = [pool.submit(guarded, task) for task in tasks]
        for future in pending:
            # Periodically return to Python to deliver Ctrl-C on Windows.
            while not future.done():
                from concurrent.futures import wait

                wait([future], timeout=0.1)
            if (row := future.result()) is not None:
                yield row
    finally:
        cancel.set()
        pool.shutdown(wait=True, cancel_futures=True)
