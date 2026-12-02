"""Filter expressions: compiled to SQL by adapters, evaluated with numpy by the oracle.

A filter is a JSON-compatible nested list:
    ["eq" | "ne" | "lt" | "le" | "gt" | "ge", field, value]
    ["in", field, [value, ...]]
    ["and", f, f, ...]   ["or", f, f, ...]   ["not", f]
"""

from __future__ import annotations

import operator
import re
from typing import Callable

import numpy as np

_SQL_CMP = {"eq": "=", "ne": "<>", "lt": "<", "le": "<=", "gt": ">", "ge": ">="}
_NP_CMP = {
    "eq": operator.eq,
    "ne": operator.ne,
    "lt": operator.lt,
    "le": operator.le,
    "gt": operator.gt,
    "ge": operator.ge,
}
_IDENT = re.compile(r"^[a-z_][a-z0-9_]*$")


def fields(f: list) -> set[str]:
    op = f[0]
    if op in _SQL_CMP or op == "in":
        return {f[1]}
    if op in ("and", "or"):
        return set().union(*(fields(x) for x in f[1:]))
    if op == "not":
        return fields(f[1])
    raise ValueError(f"unknown filter op {op!r}")


def to_sql(f: list, column: Callable[[str], str], placeholder: str) -> tuple[str, list]:
    """Compile to a SQL boolean expression; `column` maps a field name to a column reference."""
    params: list = []

    def col(name: str) -> str:
        if not _IDENT.match(name):
            raise ValueError(f"bad field name {name!r}")
        return column(name)

    def walk(node: list) -> str:
        op = node[0]
        if op in _SQL_CMP:
            params.append(node[2])
            return f"{col(node[1])} {_SQL_CMP[op]} {placeholder}"
        if op == "in":
            values = list(node[2])
            if not values:
                return "1 = 0"
            params.extend(values)
            return f"{col(node[1])} IN ({', '.join([placeholder] * len(values))})"
        if op in ("and", "or"):
            return "(" + f" {op.upper()} ".join(walk(x) for x in node[1:]) + ")"
        if op == "not":
            return f"(NOT {walk(node[1])})"
        raise ValueError(f"unknown filter op {op!r}")

    return walk(f), params


def evaluate(f: list, columns: dict[str, np.ndarray]) -> np.ndarray:
    op = f[0]
    if op in _NP_CMP:
        return np.asarray(_NP_CMP[op](columns[f[1]], f[2]), dtype=bool)
    if op == "in":
        return np.isin(columns[f[1]], list(f[2]))
    if op == "and":
        return np.logical_and.reduce([evaluate(x, columns) for x in f[1:]])
    if op == "or":
        return np.logical_or.reduce([evaluate(x, columns) for x in f[1:]])
    if op == "not":
        return ~evaluate(f[1], columns)
    raise ValueError(f"unknown filter op {op!r}")
