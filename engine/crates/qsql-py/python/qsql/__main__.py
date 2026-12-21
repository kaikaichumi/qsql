"""`python -m qsql`: the qsql command (see qsql.cli)."""

import sys

from .cli import main

sys.exit(main())
