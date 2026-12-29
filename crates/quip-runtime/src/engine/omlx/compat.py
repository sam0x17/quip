"""Launch the pinned managed server. Qwen4 pooled keys are now tracked upstream."""
from importlib.metadata import version
import sys

if version("omlx") != "0.8.9" or sys.version_info[:2] != (3, 13):
    raise RuntimeError("Quip requires Python 3.13 and the oMLX 0.8.9 profile")

from omlx.cli import main

main()
