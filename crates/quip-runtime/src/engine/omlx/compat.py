# Copyright (c) 2026 sam0x17. Adapted from the earlier install (MIT, see crate LICENSE).
"""Run the pinned oMLX release with the Qwen4 prefill cache fix."""
from functools import wraps
from importlib.metadata import version
import sys

if version("omlx") != "0.8.5" or sys.version_info[:2] != (3, 13):
    raise RuntimeError("Quip requires Python 3.13 and the patched oMLX 0.8.5 profile")

import mlx.core as mx
from omlx.scheduler import Scheduler
from omlx.cli import main


def collect_pooled_banks(cache, banks):
    if isinstance(cache, (list, tuple)):
        for item in cache:
            collect_pooled_banks(item, banks)
        return
    children = getattr(cache, "caches", None)
    if isinstance(children, (list, tuple)):
        collect_pooled_banks(children, banks)
    bank = getattr(cache, "_pooled_index_keys", None)
    if isinstance(bank, mx.array):
        banks.append(bank)


original = Scheduler._maybe_record_fixed_state_bytes


@wraps(original)
def after_prefill_chunk(self, cache_list):
    # The derived QSA pooled keys are absent from the persisted public state.
    # Without this eval they hold each preceding chunk's raw-key allocation.
    banks = []
    collect_pooled_banks(cache_list, banks)
    if banks:
        with mx.stream(self._stream):
            mx.eval(banks)
    return original(self, cache_list)


Scheduler._maybe_record_fixed_state_bytes = after_prefill_chunk
main()
