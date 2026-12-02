"""The eight acceptance tests, in spec order."""

from . import at1, at2, at4, at6, at8, capabilities

TESTS = {
    "AT-1": at1.run,
    "AT-2": at2.run,
    "AT-3": capabilities.run_at3,
    "AT-4": at4.run,
    "AT-5": capabilities.run_at5,
    "AT-6": at6.run,
    "AT-7": capabilities.run_at7,
    "AT-8": at8.run,
}
