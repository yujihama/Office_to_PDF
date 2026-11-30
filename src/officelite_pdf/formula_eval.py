"""Lightweight zero-LibreOffice Excel formula evaluator for uncached workbooks."""

from __future__ import annotations

import ast
import math
import operator
import re
from typing import Any, Callable

_COL_RE = re.compile(r"^\$?([A-Za-z]{1,3})\$?(\d+)$")
_RANGE_RE = re.compile(r"(?:(?:'([^']+)'|([A-Za-z0-9_]+))!)?\$?([A-Za-z]{1,3})\$?(\d+):\$?([A-Za-z]{1,3})\$?(\d+)")
_CELL_REF_RE = re.compile(r"(?:(?:'([^']+)'|([A-Za-z0-9_]+))!)?\$?([A-Za-z]{1,3})\$?(\d+)(?!\s*\()")


def col_to_idx(col_str: str) -> int:
    idx = 0
    for ch in col_str.upper():
        idx = idx * 26 + (ord(ch) - ord("A") + 1)
    return idx


def idx_to_col(idx: int) -> str:
    chars: list[str] = []
    while idx > 0:
        idx, rem = divmod(idx - 1, 26)
        chars.append(chr(ord("A") + rem))
    return "".join(reversed(chars))


class SheetFormulaEvaluator:
    """Evaluates common Excel formulas (`SUM`, `AVERAGE`, `MIN`, `MAX`, `COUNT`, `IF`, `ROUND`, arithmetic)
    on workbooks whose cached values are missing (e.g., generated programmatically via `openpyxl`).
    """

    def __init__(self, sheets_raw: dict[str, dict[tuple[int, int], Any]], sheets_cached: dict[str, dict[tuple[int, int], Any]]) -> None:
        self.sheets_raw = sheets_raw
        self.sheets_cached = sheets_cached
        self._memo: dict[tuple[str, int, int], Any] = {}
        self._visiting: set[tuple[str, int, int]] = set()

    def get_value(self, sheet: str, row: int, col: int) -> Any:
        key = (sheet, row, col)
        if key in self._memo:
            return self._memo[key]
        cached = self.sheets_cached.get(sheet, {}).get((row, col))
        if cached is not None:
            self._memo[key] = cached
            return cached
        raw = self.sheets_raw.get(sheet, {}).get((row, col))
        if not isinstance(raw, str) or not raw.startswith("="):
            self._memo[key] = raw
            return raw
        if key in self._visiting:
            return "#CYCLE!"
        self._visiting.add(key)
        try:
            val = self._eval_formula(sheet, raw[1:].strip())
        except Exception:
            val = raw
        finally:
            self._visiting.discard(key)
        self._memo[key] = val
        return val

    def _expand_range(self, cur_sheet: str, target_sheet: str | None, c1: str, r1: int, c2: str, r2: int) -> list[Any]:
        sh = target_sheet or cur_sheet
        ci1, ci2 = sorted((col_to_idx(c1), col_to_idx(c2)))
        ri1, ri2 = sorted((r1, r2))
        vals: list[Any] = []
        # Cap range expansion to guard memory on huge full-column references like A1:A1048576
        max_row = min(ri2, ri1 + 5000)
        for r in range(ri1, max_row + 1):
            for c in range(ci1, ci2 + 1):
                vals.append(self.get_value(sh, r, c))
        return vals

    def _eval_formula(self, sheet: str, expr: str) -> Any:
        # Handle top-level IF(cond, true_val, false_val) before range substitution
        upper = expr.upper()
        if upper.startswith("IF(") and expr.endswith(")"):
            parts = _split_top_args(expr[3:-1])
            if len(parts) in (2, 3):
                cond = self._eval_condition(sheet, parts[0])
                branch = parts[1] if cond else (parts[2] if len(parts) == 3 else "0")
                return self._eval_scalar_or_expr(sheet, branch.strip())

        return self._eval_scalar_or_expr(sheet, expr)

    def _eval_condition(self, sheet: str, cond_str: str) -> bool:
        for op_str, fn in (
            (">=", operator.ge),
            ("<=", operator.le),
            ("<>", operator.ne),
            ("!=", operator.ne),
            ("=", operator.eq),
            (">", operator.gt),
            ("<", operator.lt),
        ):
            idx = _find_top_level_op(cond_str, op_str)
            if idx != -1:
                lhs = self._eval_scalar_or_expr(sheet, cond_str[:idx].strip())
                rhs = self._eval_scalar_or_expr(sheet, cond_str[idx + len(op_str) :].strip())
                try:
                    return bool(fn(_coerce_comparable(lhs), _coerce_comparable(rhs)))
                except Exception:
                    return False
        val = self._eval_scalar_or_expr(sheet, cond_str)
        return bool(val)

    def _eval_scalar_or_expr(self, sheet: str, expr: str) -> Any:
        s = expr.strip()
        if len(s) >= 2 and s[0] == '"' and s[-1] == '"':
            return s[1:-1]

        # Substitute functions iteratively from innermost calls
        func_re = re.compile(r"\b(SUM|AVERAGE|AVG|MIN|MAX|COUNT|COUNTA|ROUND|ABS|INT)\s*\(([^()]*)\)", re.IGNORECASE)
        guard = 0
        while True:
            m = func_re.search(s)
            if not m or guard > 32:
                break
            guard += 1
            fn_name = m.group(1).upper()
            arg_body = m.group(2)
            res = self._apply_excel_func(sheet, fn_name, _split_top_args(arg_body))
            s = s[: m.start()] + repr(res) + s[m.end() :]

        # Substitute remaining single cell references
        def repl_cell(match: re.Match[str]) -> str:
            t_sh = match.group(1) or match.group(2) or sheet
            col_s = match.group(3)
            row_i = int(match.group(4))
            v = self.get_value(t_sh, row_i, col_to_idx(col_s))
            if v is None or v == "":
                return "0"
            if isinstance(v, (int, float)):
                return repr(v)
            try:
                return repr(float(v))
            except Exception:
                return repr(str(v))

        s_sub = _CELL_REF_RE.sub(repl_cell, s).replace("^", "**")
        return _safe_math_eval(s_sub)

    def _collect_numeric_args(self, sheet: str, args: list[str]) -> list[float]:
        nums: list[float] = []
        for a in args:
            a_str = a.strip()
            rm = _RANGE_RE.fullmatch(a_str)
            if rm:
                t_sh = rm.group(1) or rm.group(2)
                raw_vals = self._expand_range(sheet, t_sh, rm.group(3), int(rm.group(4)), rm.group(5), int(rm.group(6)))
                for rv in raw_vals:
                    if isinstance(rv, (int, float)) and not isinstance(rv, bool):
                        nums.append(float(rv))
            else:
                v = self._eval_scalar_or_expr(sheet, a_str)
                if isinstance(v, (int, float)) and not isinstance(v, bool):
                    nums.append(float(v))
        return nums

    def _apply_excel_func(self, sheet: str, fn_name: str, args: list[str]) -> float | int:
        if fn_name == "COUNTA":
            cnt = 0
            for a in args:
                rm = _RANGE_RE.fullmatch(a.strip())
                if rm:
                    vals = self._expand_range(sheet, rm.group(1) or rm.group(2), rm.group(3), int(rm.group(4)), rm.group(5), int(rm.group(6)))
                    cnt += sum(1 for v in vals if v is not None and v != "")
                else:
                    v = self._eval_scalar_or_expr(sheet, a.strip())
                    if v is not None and v != "":
                        cnt += 1
            return cnt

        nums = self._collect_numeric_args(sheet, args)
        if fn_name == "SUM":
            return sum(nums)
        if fn_name in ("AVERAGE", "AVG"):
            return sum(nums) / len(nums) if nums else 0.0
        if fn_name == "MIN":
            return min(nums) if nums else 0.0
        if fn_name == "MAX":
            return max(nums) if nums else 0.0
        if fn_name == "COUNT":
            return len(nums)
        if fn_name == "ROUND":
            val = nums[0] if nums else 0.0
            digits = int(nums[1]) if len(nums) > 1 else 0
            return round(val, digits)
        if fn_name == "ABS":
            return abs(nums[0]) if nums else 0.0
        if fn_name == "INT":
            return math.floor(nums[0]) if nums else 0
        return 0.0


def _split_top_args(s: str) -> list[str]:
    parts: list[str] = []
    cur: list[str] = []
    depth = 0
    in_quotes = False
    for ch in s:
        if ch == '"':
            in_quotes = not in_quotes
            cur.append(ch)
        elif not in_quotes:
            if ch == "(":
                depth += 1
                cur.append(ch)
            elif ch == ")":
                depth = max(0, depth - 1)
                cur.append(ch)
            elif ch == "," and depth == 0:
                parts.append("".join(cur))
                cur = []
            else:
                cur.append(ch)
        else:
            cur.append(ch)
    if cur or s.endswith(","):
        parts.append("".join(cur))
    return [p for p in parts if p != ""]


def _find_top_level_op(s: str, op_str: str) -> int:
    depth = 0
    in_quotes = False
    n = len(op_str)
    for i in range(len(s) - n + 1):
        ch = s[i]
        if ch == '"':
            in_quotes = not in_quotes
        elif not in_quotes:
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth = max(0, depth - 1)
            elif depth == 0 and s[i : i + n] == op_str:
                return i
    return -1


def _coerce_comparable(v: Any) -> Any:
    if v is None:
        return 0.0
    if isinstance(v, (int, float)):
        return float(v)
    try:
        return float(v)
    except Exception:
        return str(v)


_SAFE_BIN_OPS: dict[type[ast.operator], Callable[[Any, Any], Any]] = {
    ast.Add: operator.add,
    ast.Sub: operator.sub,
    ast.Mult: operator.mul,
    ast.Div: operator.truediv,
    ast.Pow: operator.pow,
    ast.Mod: operator.mod,
}


def _safe_math_eval(expr: str) -> Any:
    node = ast.parse(expr, mode="eval").body

    def _eval(n: ast.AST) -> Any:
        if isinstance(n, ast.Constant):
            return n.value
        if isinstance(n, ast.UnaryOp) and isinstance(n.op, (ast.UAdd, ast.USub)):
            val = _eval(n.operand)
            return +val if isinstance(n.op, ast.UAdd) else -val
        if isinstance(n, ast.BinOp) and type(n.op) in _SAFE_BIN_OPS:
            left = _eval(n.left)
            right = _eval(n.right)
            if isinstance(n.op, ast.Div) and right == 0:
                return 0.0
            return _SAFE_BIN_OPS[type(n.op)](left, right)
        raise ValueError(f"Unsupported expression node: {type(n).__name__}")

    res = _eval(node)
    if isinstance(res, float) and res.is_integer():
        return int(res)
    return res
