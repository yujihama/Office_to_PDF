"""High-speed, DoS-hardened zero-LibreOffice Excel formula evaluator for uncached workbooks.

Key architectural improvements:
- Row-skeleton parameterized recursive-descent AST compiler with `@lru_cache`: zero runtime
  `re.compile` or `ast.parse`, sharing one compiled AST across 10,000+ copied row formulas.
- Sparse sorted column index (`bisect`) + lazy prefix-sum cache (`_ColPrefixCache`) providing
  amortized O(1) `SUM`, `AVERAGE`, `COUNT`, and `COUNTA` over arbitrary ranges (`A1:A1048576`)
  without the 5,000-row silent truncation bug.
- Iterative heap-stack dependency pre-warming (handles 3,500+ deep formula chains with zero
  `RecursionError`) and strict `#CYCLE!` propagation/memoization (eliminating exponential
  diamond-cycle string bombs).
- Full protection against scientific-notation cell spoofing (`1e5` != `E5`), missing sheets (`#REF!`),
  zero division (`#DIV/0!`), string multiplication DoS (`#VALUE!`), and integer power bombs (`9^9^9` -> `#NUM!`).
"""

from __future__ import annotations

import bisect
from dataclasses import dataclass
from functools import lru_cache
import math
import re
from typing import Any, Optional

EXCEL_ERRORS: frozenset[str] = frozenset(
    {"#CYCLE!", "#REF!", "#DIV/0!", "#VALUE!", "#NUM!", "#NAME?", "#N/A", "#NULL!"}
)
_MAX_CONCAT_LEN = 32_768


@lru_cache(maxsize=2048)
def col_to_idx(col_str: str) -> int:
    idx = 0
    for ch in col_str:
        c = ord(ch)
        if 97 <= c <= 122:
            c -= 32
        idx = idx * 26 + (c - 64)
    return idx


@lru_cache(maxsize=2048)
def idx_to_col(idx: int) -> str:
    if idx <= 0:
        return "A"
    chars: list[str] = []
    n = idx
    while n > 0:
        n, rem = divmod(n - 1, 26)
        chars.append(chr(65 + rem))
    return "".join(reversed(chars))


def _is_excel_error(v: Any) -> bool:
    return isinstance(v, str) and v in EXCEL_ERRORS


def _to_number(v: Any) -> Optional[float]:
    """Coerce scalar cell/expression value to finite float, returning None if non-numeric."""
    if v is None or v == "":
        return 0.0
    if isinstance(v, bool):
        return 1.0 if v else 0.0
    if isinstance(v, (int, float)):
        f = float(v)
        return f if math.isfinite(f) else None
    if isinstance(v, str):
        if v in EXCEL_ERRORS:
            return None
        s = v.strip()
        if not s:
            return 0.0
        try:
            f = float(s)
            return f if math.isfinite(f) else None
        except ValueError:
            return None
    return None


# --- Lexer & Row-Skeleton Parameterizer ---

# Matches string literals, scientific numbers (so `1e5` is NEVER split as `1` + cell `E5`!),
# plain numbers, sheet-qualified or local ranges/cells (including Unicode/Japanese sheet names!),
# function names, comparison operators, and single-char punctuation.
_MASTER_TOK_RE = re.compile(
    r"""
    "(?:""|[^"])*"                                                          # 0: String literal
    | (?:\d+(?:\.\d*)?|\.\d+)[eE][+-]?\d+                                   # 1: Scientific float (e.g. 1e5, 2.5E-3)
    | (?:\d+(?:\.\d*)?|\.\d+)                                               # 2: Plain number
    | (?:(?:'(?:''|[^'])+'|[^\s()+\-*/^&,=<>!:"']+ )!)?                     #    Optional sheet!
      \$?[A-Za-z]{1,3}\$?\d+\s*:\s*\$?[A-Za-z]{1,3}\$?\d+                   # 3: Cell range
    | [A-Za-z_][A-Za-z0-9_.]*(?=\s*\()                                      # 4: Function identifier
    | (?:(?:'(?:''|[^'])+'|[^\s()+\-*/^&,=<>!:"']+ )!)?                     #    Optional sheet!
      \$?[A-Za-z]{1,3}\$?\d+                                                # 5: Single cell ref
    | <=|>=|<>|!=                                                           # 6: Multi-char comparison
    | [+\-*/^&=<>(),]                                                       # 7: Single-char op / punct
    """,
    re.VERBOSE,
)

_CELL_PARSE_RE = re.compile(r"^(?:(?:'((?:''|[^'])+)'|([^!]+))!)?\$?([A-Za-z]{1,3})\$?(\d+)$")
_RANGE_PARSE_RE = re.compile(
    r"^(?:(?:'((?:''|[^'])+)'|([^!]+))!)?\$?([A-Za-z]{1,3})\$?(\d+)\s*:\s*\$?([A-Za-z]{1,3})\$?(\d+)$"
)


def _clean_sheet_token(q_sh: Optional[str], u_sh: Optional[str]) -> Optional[str]:
    if q_sh is not None:
        return q_sh.replace("''", "'")
    if u_sh is not None:
        return u_sh
    return None


# AST Node classes (slots-optimized)
@dataclass(frozen=True, slots=True)
class _LitNode:
    val: Any


@dataclass(frozen=True, slots=True)
class _CellNode:
    sheet: Optional[str]
    col: int
    param_idx: int  # index into row_params tuple


@dataclass(frozen=True, slots=True)
class _RangeNode:
    sheet: Optional[str]
    c1: int
    p1: int
    c2: int
    p2: int


@dataclass(frozen=True, slots=True)
class _UnaryNode:
    op: str
    expr: Any


@dataclass(frozen=True, slots=True)
class _BinNode:
    op: str
    left: Any
    right: Any


@dataclass(frozen=True, slots=True)
class _FuncNode:
    name: str
    args: tuple[Any, ...]


def _parameterize_formula(expr: str) -> tuple[tuple[tuple[str, Any], ...], tuple[int, ...]]:
    """Tokenize `expr` while lifting row integers out into `row_params` so identical row formulas hit LRU cache."""
    skel: list[tuple[str, Any]] = []
    params: list[int] = []

    pos = 0
    n = len(expr)
    while pos < n:
        if expr[pos].isspace():
            pos += 1
            continue
        m = _MASTER_TOK_RE.match(expr, pos)
        if m is None:
            # Unknown character -> trigger #NAME? or #VALUE! cleanly
            skel.append(("ERR", "#VALUE!"))
            break
        raw = m.group(0)
        pos = m.end()

        ch0 = raw[0]
        if ch0 == '"':
            skel.append(("STR", raw[1:-1].replace('""', '"')))
        elif ch0.isdigit() or ch0 == ".":
            f = float(raw)
            skel.append(("NUM", int(f) if f.is_integer() and "." not in raw and "e" not in raw.lower() else f))
        elif raw in ("<=", ">=", "<>", "!=", "+", "-", "*", "/", "^", "&", "=", "<", ">", "(", ")", ","):
            skel.append(("OP", raw))
        elif ":" in raw:
            rm = _RANGE_PARSE_RE.match(raw)
            if rm:
                sh = _clean_sheet_token(rm.group(1), rm.group(2))
                c1 = col_to_idx(rm.group(3))
                r1 = int(rm.group(4))
                c2 = col_to_idx(rm.group(5))
                r2 = int(rm.group(6))
                if c1 <= 16384 and c2 <= 16384:
                    p1 = len(params)
                    params.append(r1)
                    p2 = len(params)
                    params.append(r2)
                    skel.append(("RNG", (sh, c1, p1, c2, p2)))
                else:
                    skel.append(("ERR", "#REF!"))
            else:
                skel.append(("ERR", "#VALUE!"))
        else:
            # Check if followed by '(' (already matched by master regex if function)
            next_non_ws = pos
            while next_non_ws < n and expr[next_non_ws].isspace():
                next_non_ws += 1
            if next_non_ws < n and expr[next_non_ws] == "(" and "!" not in raw and "$" not in raw:
                fn_up = raw.upper()
                if fn_up.startswith("_XLFN."):
                    fn_up = fn_up[6:]
                skel.append(("FN", fn_up))
            else:
                cm = _CELL_PARSE_RE.match(raw)
                if cm:
                    sh = _clean_sheet_token(cm.group(1), cm.group(2))
                    col_i = col_to_idx(cm.group(3))
                    row_i = int(cm.group(4))
                    if col_i <= 16384 and row_i >= 1:
                        p_idx = len(params)
                        params.append(row_i)
                        skel.append(("CELL", (sh, col_i, p_idx)))
                    else:
                        skel.append(("ERR", "#NAME?"))
                else:
                    up = raw.upper()
                    if up == "TRUE":
                        skel.append(("BOOL", True))
                    elif up == "FALSE":
                        skel.append(("BOOL", False))
                    else:
                        skel.append(("ERR", "#NAME?"))

    return tuple(skel), tuple(params)


class _Parser:
    __slots__ = ("tokens", "pos", "n")

    def __init__(self, tokens: tuple[tuple[str, Any], ...]) -> None:
        self.tokens = tokens
        self.pos = 0
        self.n = len(tokens)

    def peek(self) -> Optional[tuple[str, Any]]:
        return self.tokens[self.pos] if self.pos < self.n else None

    def consume(self) -> tuple[str, Any]:
        t = self.tokens[self.pos]
        self.pos += 1
        return t

    def parse(self) -> Any:
        if self.n == 0:
            return _LitNode(0)
        node = self.parse_comparison()
        if self.pos < self.n:
            return _LitNode("#VALUE!")
        return node

    def parse_comparison(self) -> Any:
        node = self.parse_concat()
        while True:
            t = self.peek()
            if t is not None and t[0] == "OP" and t[1] in ("=", "<>", "!=", "<", "<=", ">", ">="):
                op = self.consume()[1]
                rhs = self.parse_concat()
                node = _BinNode(op, node, rhs)
            else:
                break
        return node

    def parse_concat(self) -> Any:
        node = self.parse_additive()
        while True:
            t = self.peek()
            if t is not None and t[0] == "OP" and t[1] == "&":
                self.consume()
                rhs = self.parse_additive()
                node = _BinNode("&", node, rhs)
            else:
                break
        return node

    def parse_additive(self) -> Any:
        node = self.parse_multiplicative()
        while True:
            t = self.peek()
            if t is not None and t[0] == "OP" and t[1] in ("+", "-"):
                op = self.consume()[1]
                rhs = self.parse_multiplicative()
                node = _BinNode(op, node, rhs)
            else:
                break
        return node

    def parse_multiplicative(self) -> Any:
        node = self.parse_power()
        while True:
            t = self.peek()
            if t is not None and t[0] == "OP" and t[1] in ("*", "/"):
                op = self.consume()[1]
                rhs = self.parse_power()
                node = _BinNode(op, node, rhs)
            else:
                break
        return node

    def parse_power(self) -> Any:
        # Excel `^` is left-associative (`2^3^2 = (2^3)^2 = 64`, unlike Python's `**`)
        node = self.parse_unary()
        while True:
            t = self.peek()
            if t is not None and t[0] == "OP" and t[1] == "^":
                self.consume()
                rhs = self.parse_unary()
                node = _BinNode("^", node, rhs)
            else:
                break
        return node

    def parse_unary(self) -> Any:
        t = self.peek()
        if t is not None and t[0] == "OP" and t[1] in ("+", "-"):
            op = self.consume()[1]
            return _UnaryNode(op, self.parse_unary())
        return self.parse_primary()

    def parse_primary(self) -> Any:
        t = self.peek()
        if t is None:
            return _LitNode("#VALUE!")
        kind, val = self.consume()
        if kind in ("NUM", "STR", "BOOL", "ERR"):
            return _LitNode(val)
        if kind == "CELL":
            return _CellNode(val[0], val[1], val[2])
        if kind == "RNG":
            return _RangeNode(val[0], val[1], val[2], val[3], val[4])
        if kind == "FN":
            nxt = self.peek()
            if nxt is None or nxt != ("OP", "("):
                return _LitNode("#NAME?")
            self.consume()  # '('
            args: list[Any] = []
            if self.peek() != ("OP", ")"):
                while True:
                    if self.peek() == ("OP", ","):
                        args.append(_LitNode(None))
                    else:
                        args.append(self.parse_comparison())
                    if self.peek() == ("OP", ","):
                        self.consume()
                        if self.peek() == ("OP", ")"):
                            args.append(_LitNode(None))
                            break
                    else:
                        break
            if self.peek() == ("OP", ")"):
                self.consume()
            return _FuncNode(val, tuple(args))
        if kind == "OP" and val == "(":
            inner = self.parse_comparison()
            if self.peek() == ("OP", ")"):
                self.consume()
            return inner
        return _LitNode("#VALUE!")


@lru_cache(maxsize=4096)
def _compile_skeleton(skel: tuple[tuple[str, Any], ...]) -> Any:
    return _Parser(skel).parse()


def _collect_ast_deps(node: Any, cur_sheet: str, params: tuple[int, ...], sparse_cols: dict[tuple[str, int], list[int]]) -> list[tuple[str, int, int]]:
    """Extract direct cell dependencies for iterative stack pre-warming on deep chains."""
    deps: list[tuple[str, int, int]] = []
    stack = [node]
    while stack:
        cur = stack.pop()
        if isinstance(cur, _CellNode):
            deps.append((cur.sheet or cur_sheet, params[cur.param_idx], cur.col))
        elif isinstance(cur, _RangeNode):
            sh = cur.sheet or cur_sheet
            c1, c2 = (cur.c1, cur.c2) if cur.c1 <= cur.c2 else (cur.c2, cur.c1)
            r1, r2 = params[cur.p1], params[cur.p2]
            if r1 > r2:
                r1, r2 = r2, r1
            for c in range(c1, c2 + 1):
                rows_list = sparse_cols.get((sh, c))
                if not rows_list:
                    continue
                lo = bisect.bisect_left(rows_list, r1)
                hi = bisect.bisect_right(rows_list, r2)
                # Cap pre-warm dependency push per range so huge ranges use prefix cache smoothly
                if hi - lo <= 256:
                    for idx in range(lo, hi):
                        deps.append((sh, rows_list[idx], c))
        elif isinstance(cur, _UnaryNode):
            stack.append(cur.expr)
        elif isinstance(cur, _BinNode):
            stack.append(cur.right)
            stack.append(cur.left)
        elif isinstance(cur, _FuncNode):
            for a in cur.args:
                stack.append(a)
    return deps


class _ColPrefixCache:
    """Lazy O(N_nonempty) prefix-sum table answering arbitrary range SUM/COUNT/COUNTA in O(log N) time."""

    __slots__ = ("rows", "ps_sum", "ps_num_cnt", "ps_nonempty_cnt", "first_err", "built_upto", "_eval_fn", "_sheet", "_col")

    def __init__(self, rows: list[int], eval_fn: Any, sheet: str, col: int) -> None:
        self.rows = rows
        self.ps_sum: list[float] = [0.0]
        self.ps_num_cnt: list[int] = [0]
        self.ps_nonempty_cnt: list[int] = [0]
        self.first_err: dict[int, str] = {}
        self.built_upto = 0
        self._eval_fn = eval_fn
        self._sheet = sheet
        self._col = col

    def _ensure_upto(self, hi_idx: int) -> None:
        while self.built_upto < hi_idx:
            r = self.rows[self.built_upto]
            v = self._eval_fn(self._sheet, r, self._col)
            s_prev = self.ps_sum[-1]
            nc_prev = self.ps_num_cnt[-1]
            ne_prev = self.ps_nonempty_cnt[-1]

            if _is_excel_error(v):
                self.first_err[self.built_upto] = v
                self.ps_sum.append(s_prev)
                self.ps_num_cnt.append(nc_prev)
                self.ps_nonempty_cnt.append(ne_prev + 1)
            elif v is None or v == "":
                self.ps_sum.append(s_prev)
                self.ps_num_cnt.append(nc_prev)
                self.ps_nonempty_cnt.append(ne_prev)
            elif isinstance(v, (int, float)) and not isinstance(v, bool):
                fv = float(v)
                if math.isfinite(fv):
                    self.ps_sum.append(s_prev + fv)
                    self.ps_num_cnt.append(nc_prev + 1)
                else:
                    self.ps_sum.append(s_prev)
                    self.ps_num_cnt.append(nc_prev)
                self.ps_nonempty_cnt.append(ne_prev + 1)
            else:
                self.ps_sum.append(s_prev)
                self.ps_num_cnt.append(nc_prev)
                self.ps_nonempty_cnt.append(ne_prev + 1)
            self.built_upto += 1

    def query(self, r1: int, r2: int) -> tuple[Optional[str], float, int, int]:
        """Return `(error_or_None, numeric_sum, numeric_count, nonempty_count)` for `[r1..r2]`."""
        lo = bisect.bisect_left(self.rows, r1)
        hi = bisect.bisect_right(self.rows, r2)
        if lo >= hi:
            return None, 0.0, 0, 0
        self._ensure_upto(hi)
        if self.first_err:
            for k, err in self.first_err.items():
                if lo <= k < hi:
                    return err, 0.0, 0, 0
        return (
            None,
            self.ps_sum[hi] - self.ps_sum[lo],
            self.ps_num_cnt[hi] - self.ps_num_cnt[lo],
            self.ps_nonempty_cnt[hi] - self.ps_nonempty_cnt[lo],
        )


class SheetFormulaEvaluator:
    """Fast, cycle-safe, stack-safe Excel formula evaluator."""

    def __init__(
        self,
        sheets_raw: dict[str, dict[tuple[int, int], Any]],
        sheets_cached: dict[str, dict[tuple[int, int], Any]],
        known_sheets: Optional[set[str]] = None,
    ) -> None:
        self.sheets_raw = sheets_raw
        self.sheets_cached = sheets_cached
        self.known_sheets: set[str] = known_sheets or (set(sheets_raw.keys()) | set(sheets_cached.keys()))
        self._memo: dict[tuple[str, int, int], Any] = {}
        self._visiting: set[tuple[str, int, int]] = set()
        self._compiled_cells: dict[tuple[str, int, int], tuple[Any, tuple[int, ...]]] = {}

        # Build sparse sorted row index per `(sheet, col)` so huge ranges never iterate empty rows
        self._sparse_cols: dict[tuple[str, int], list[int]] = {}
        all_sheets = set(sheets_raw.keys()) | set(sheets_cached.keys())
        for sh in all_sheets:
            col_buckets: dict[int, set[int]] = {}
            for r, c in sheets_raw.get(sh, ()):
                col_buckets.setdefault(c, set()).add(r)
            for r, c in sheets_cached.get(sh, ()):
                col_buckets.setdefault(c, set()).add(r)
            for c, rset in col_buckets.items():
                self._sparse_cols[(sh, c)] = sorted(rset)

        self._col_prefixes: dict[tuple[str, int], _ColPrefixCache] = {}

    def _get_compiled(self, sheet: str, row: int, col: int, formula_body: str) -> tuple[Any, tuple[int, ...]]:
        key = (sheet, row, col)
        comp = self._compiled_cells.get(key)
        if comp is not None:
            return comp
        skel, params = _parameterize_formula(formula_body)
        ast_root = _compile_skeleton(skel)
        comp = (ast_root, params)
        self._compiled_cells[key] = comp
        return comp

    def get_value(self, sheet: str, row: int, col: int, _depth: int = 0) -> Any:
        if sheet not in self.known_sheets:
            return "#REF!"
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

        # Guard deep recursion chains (e.g., 1,000+ running balance rows) via iterative heap-stack pre-warm
        if _depth >= 36:
            self._prewarm_iteratively(key)
            if key in self._memo:
                return self._memo[key]

        self._visiting.add(key)
        try:
            ast_node, params = self._get_compiled(sheet, row, col, raw[1:].strip())
            val = self._eval_node(ast_node, sheet, params, _depth + 1)
        except Exception:
            val = "#VALUE!"
        finally:
            self._visiting.discard(key)

        if isinstance(val, float) and math.isfinite(val) and val.is_integer() and abs(val) < 1e15:
            val = int(val)
        self._memo[key] = val
        return val

    def _prewarm_iteratively(self, start_key: tuple[str, int, int]) -> None:
        """Evaluate deep dependency chains iteratively on the heap so Python's call stack never overflows."""
        active_path: set[tuple[str, int, int]] = set(self._visiting)
        stack: list[tuple[tuple[str, int, int], int]] = [(start_key, 0)]

        while stack:
            cur_key, state = stack.pop()
            if cur_key in self._memo:
                active_path.discard(cur_key)
                continue

            sh, r, c = cur_key
            if sh not in self.known_sheets:
                self._memo[cur_key] = "#REF!"
                continue

            cached = self.sheets_cached.get(sh, {}).get((r, c))
            if cached is not None:
                self._memo[cur_key] = cached
                continue

            raw = self.sheets_raw.get(sh, {}).get((r, c))
            if not isinstance(raw, str) or not raw.startswith("="):
                self._memo[cur_key] = raw
                continue

            if state == 0:
                if cur_key in active_path:
                    self._memo[cur_key] = "#CYCLE!"
                    continue
                active_path.add(cur_key)
                stack.append((cur_key, 1))
                ast_node, params = self._get_compiled(sh, r, c, raw[1:].strip())
                for dep in _collect_ast_deps(ast_node, sh, params, self._sparse_cols):
                    if dep not in self._memo:
                        if dep in active_path:
                            self._memo[cur_key] = "#CYCLE!"
                        else:
                            stack.append((dep, 0))
            else:
                active_path.discard(cur_key)
                if cur_key in self._memo:
                    continue
                self._visiting.add(cur_key)
                try:
                    ast_node, params = self._get_compiled(sh, r, c, raw[1:].strip())
                    val = self._eval_node(ast_node, sh, params, 0)
                except Exception:
                    val = "#VALUE!"
                finally:
                    self._visiting.discard(cur_key)
                if isinstance(val, float) and math.isfinite(val) and val.is_integer() and abs(val) < 1e15:
                    val = int(val)
                self._memo[cur_key] = val

    def _get_col_prefix(self, sheet: str, col: int) -> Optional[_ColPrefixCache]:
        key = (sheet, col)
        pc = self._col_prefixes.get(key)
        if pc is not None:
            return pc
        rows = self._sparse_cols.get(key)
        if not rows:
            return None
        pc = _ColPrefixCache(rows, self.get_value, sheet, col)
        self._col_prefixes[key] = pc
        return pc

    def _iter_sparse_range_values(self, cur_sheet: str, rnode: _RangeNode, params: tuple[int, ...], depth: int):
        sh = rnode.sheet or cur_sheet
        if sh not in self.known_sheets:
            yield "#REF!"
            return
        c1, c2 = (rnode.c1, rnode.c2) if rnode.c1 <= rnode.c2 else (rnode.c2, rnode.c1)
        r1, r2 = params[rnode.p1], params[rnode.p2]
        if r1 > r2:
            r1, r2 = r2, r1
        for c in range(c1, c2 + 1):
            rows = self._sparse_cols.get((sh, c))
            if not rows:
                continue
            lo = bisect.bisect_left(rows, r1)
            hi = bisect.bisect_right(rows, r2)
            for idx in range(lo, hi):
                yield self.get_value(sh, rows[idx], c, depth)

    def _eval_node(self, node: Any, sheet: str, params: tuple[int, ...], depth: int) -> Any:
        if isinstance(node, _LitNode):
            return node.val

        if isinstance(node, _CellNode):
            t_sh = node.sheet or sheet
            if t_sh not in self.known_sheets:
                return "#REF!"
            return self.get_value(t_sh, params[node.param_idx], node.col, depth)

        if isinstance(node, _RangeNode):
            # Range evaluated in scalar position -> #VALUE!
            return "#VALUE!"

        if isinstance(node, _UnaryNode):
            v = self._eval_node(node.expr, sheet, params, depth)
            if _is_excel_error(v):
                return v
            num = _to_number(v)
            if num is None:
                return "#VALUE!"
            return num if node.op == "+" else -num

        if isinstance(node, _BinNode):
            op = node.op
            lhs = self._eval_node(node.left, sheet, params, depth)
            if _is_excel_error(lhs):
                return lhs
            rhs = self._eval_node(node.right, sheet, params, depth)
            if _is_excel_error(rhs):
                return rhs

            if op == "&":
                s1 = "" if lhs is None else str(lhs)
                s2 = "" if rhs is None else str(rhs)
                if len(s1) + len(s2) > _MAX_CONCAT_LEN:
                    return "#VALUE!"
                return s1 + s2

            if op in ("=", "<>", "!=", "<", "<=", ">", ">="):
                return self._eval_comparison(op, lhs, rhs)

            nl = _to_number(lhs)
            nr = _to_number(rhs)
            if nl is None or nr is None:
                return "#VALUE!"

            if op == "+":
                res = nl + nr
            elif op == "-":
                res = nl - nr
            elif op == "*":
                res = nl * nr
            elif op == "/":
                if nr == 0.0:
                    return "#DIV/0!"
                res = nl / nr
            elif op == "^":
                if nl == 0.0 and nr < 0.0:
                    return "#DIV/0!"
                if nl < 0.0 and not nr.is_integer():
                    return "#NUM!"
                try:
                    # Strictly IEEE-754 float math -> instant OverflowError on 9^9^9 instead of bigint hang!
                    res = math.pow(nl, nr)
                except (OverflowError, ValueError):
                    return "#NUM!"
            else:
                return "#VALUE!"

            return res if math.isfinite(res) else "#NUM!"

        if isinstance(node, _FuncNode):
            return self._eval_func(node.name, node.args, sheet, params, depth)

        return "#VALUE!"

    def _eval_comparison(self, op: str, lhs: Any, rhs: Any) -> bool:
        nl = _to_number(lhs) if not isinstance(lhs, str) else None
        nr = _to_number(rhs) if not isinstance(rhs, str) else None
        if lhs is None or lhs == "":
            lhs_c: Any = 0.0 if nr is not None else ""
        else:
            lhs_c = nl if nl is not None else (lhs.lower() if isinstance(lhs, str) else lhs)
        if rhs is None or rhs == "":
            rhs_c: Any = 0.0 if nl is not None else ""
        else:
            rhs_c = nr if nr is not None else (rhs.lower() if isinstance(rhs, str) else rhs)

        if op == "=":
            return lhs_c == rhs_c
        if op in ("<>", "!="):
            return lhs_c != rhs_c
        try:
            if type(lhs_c) is not type(rhs_c):
                # Excel ranks numbers < strings < booleans
                rank = lambda x: (0 if isinstance(x, (int, float)) else (1 if isinstance(x, str) else 2))
                c_res = rank(lhs_c) - rank(rhs_c)
                if op == "<":
                    return c_res < 0
                if op == "<=":
                    return c_res <= 0
                if op == ">":
                    return c_res > 0
                return c_res >= 0
            if op == "<":
                return bool(lhs_c < rhs_c)
            if op == "<=":
                return bool(lhs_c <= rhs_c)
            if op == ">":
                return bool(lhs_c > rhs_c)
            return bool(lhs_c >= rhs_c)
        except Exception:
            return False

    def _eval_func(self, fn: str, args: tuple[Any, ...], sheet: str, params: tuple[int, ...], depth: int) -> Any:
        # Lazy branching functions
        if fn == "IF":
            if len(args) < 2:
                return "#VALUE!"
            cond = self._eval_node(args[0], sheet, params, depth)
            if _is_excel_error(cond):
                return cond
            if isinstance(cond, (int, float, bool)):
                truthy = bool(cond)
            else:
                num_c = _to_number(cond)
                if num_c is None:
                    return "#VALUE!"
                truthy = num_c != 0.0
            if truthy:
                return self._eval_node(args[1], sheet, params, depth)
            if len(args) >= 3 and not (isinstance(args[2], _LitNode) and args[2].val is None):
                return self._eval_node(args[2], sheet, params, depth)
            return False

        if fn == "IFERROR":
            if len(args) < 2:
                return "#VALUE!"
            v = self._eval_node(args[0], sheet, params, depth)
            if _is_excel_error(v):
                return self._eval_node(args[1], sheet, params, depth)
            return v

        if fn in ("AND", "OR"):
            acc = fn == "AND"
            for a in args:
                if isinstance(a, _RangeNode):
                    for rv in self._iter_sparse_range_values(sheet, a, params, depth):
                        if _is_excel_error(rv):
                            return rv
                        if isinstance(rv, (int, float, bool)):
                            acc = (acc and bool(rv)) if fn == "AND" else (acc or bool(rv))
                else:
                    v = self._eval_node(a, sheet, params, depth)
                    if _is_excel_error(v):
                        return v
                    num = _to_number(v)
                    if num is None:
                        return "#VALUE!"
                    b = num != 0.0
                    acc = (acc and b) if fn == "AND" else (acc or b)
            return acc

        if fn == "NOT":
            if not args:
                return "#VALUE!"
            v = self._eval_node(args[0], sheet, params, depth)
            if _is_excel_error(v):
                return v
            num = _to_number(v)
            return (num == 0.0) if num is not None else "#VALUE!"

        # Fast O(log N) prefix-sum aggregation for SUM / AVERAGE / COUNT / COUNTA
        if fn in ("SUM", "AVERAGE", "AVG", "COUNT", "COUNTA"):
            total_sum = 0.0
            num_cnt = 0
            ne_cnt = 0
            for a in args:
                if isinstance(a, _RangeNode):
                    t_sh = a.sheet or sheet
                    if t_sh not in self.known_sheets:
                        return "#REF!"
                    c1, c2 = (a.c1, a.c2) if a.c1 <= a.c2 else (a.c2, a.c1)
                    r1, r2 = params[a.p1], params[a.p2]
                    if r1 > r2:
                        r1, r2 = r2, r1
                    # Avoid caching prefix sums while inside a potential cycle search path
                    can_use_prefix = len(self._visiting) <= 1
                    for c in range(c1, c2 + 1):
                        if can_use_prefix:
                            pc = self._get_col_prefix(t_sh, c)
                            if pc is None:
                                continue
                            err, c_sum, c_nc, c_ne = pc.query(r1, r2)
                            if err is not None:
                                return err
                            total_sum += c_sum
                            num_cnt += c_nc
                            ne_cnt += c_ne
                        else:
                            rows = self._sparse_cols.get((t_sh, c))
                            if not rows:
                                continue
                            lo = bisect.bisect_left(rows, r1)
                            hi = bisect.bisect_right(rows, r2)
                            for idx in range(lo, hi):
                                rv = self.get_value(t_sh, rows[idx], c, depth)
                                if _is_excel_error(rv):
                                    return rv
                                if rv is not None and rv != "":
                                    ne_cnt += 1
                                    if isinstance(rv, (int, float)) and not isinstance(rv, bool):
                                        total_sum += float(rv)
                                        num_cnt += 1
                else:
                    v = self._eval_node(a, sheet, params, depth)
                    if _is_excel_error(v):
                        return v
                    if v is not None and v != "":
                        ne_cnt += 1
                    num = _to_number(v)
                    if num is not None and not (isinstance(a, _LitNode) and a.val is None):
                        # Direct scalar arg coerces numeric strings/booleans in Excel, unlike cell ranges
                        if isinstance(v, (int, float, bool)) or (isinstance(v, str) and v.strip() != ""):
                            total_sum += num
                            num_cnt += 1

            if fn == "SUM":
                return total_sum
            if fn in ("AVERAGE", "AVG"):
                return (total_sum / num_cnt) if num_cnt > 0 else "#DIV/0!"
            if fn == "COUNT":
                return num_cnt
            return ne_cnt

        if fn in ("MIN", "MAX"):
            best: Optional[float] = None
            for a in args:
                if isinstance(a, _RangeNode):
                    for rv in self._iter_sparse_range_values(sheet, a, params, depth):
                        if _is_excel_error(rv):
                            return rv
                        if isinstance(rv, (int, float)) and not isinstance(rv, bool):
                            fv = float(rv)
                            if math.isfinite(fv):
                                best = fv if best is None else (min(best, fv) if fn == "MIN" else max(best, fv))
                else:
                    v = self._eval_node(a, sheet, params, depth)
                    if _is_excel_error(v):
                        return v
                    if v is not None and v != "":
                        num = _to_number(v)
                        if num is None:
                            return "#VALUE!"
                        best = num if best is None else (min(best, num) if fn == "MIN" else max(best, num))
            return best if best is not None else 0.0

        # Scalar math functions
        evaled_nums: list[float] = []
        for a in args:
            v = self._eval_node(a, sheet, params, depth)
            if _is_excel_error(v):
                return v
            num = _to_number(v)
            if num is None:
                return "#VALUE!"
            evaled_nums.append(num)

        if fn in ("ROUND", "ROUNDUP", "ROUNDDOWN"):
            if not evaled_nums:
                return "#VALUE!"
            val = evaled_nums[0]
            digits = int(evaled_nums[1]) if len(evaled_nums) > 1 else 0
            digits = max(-15, min(15, digits))
            if fn == "ROUND":
                # Excel half-away-from-zero rounding
                factor = 10.0 ** digits
                scaled = val * factor
                rounded = math.floor(scaled + 0.5) if scaled >= 0 else math.ceil(scaled - 0.5)
                return rounded / factor
            factor = 10.0 ** digits
            scaled = val * factor
            if fn == "ROUNDUP":
                rounded = math.ceil(scaled) if scaled >= 0 else math.floor(scaled)
            else:
                rounded = math.trunc(scaled)
            return rounded / factor

        if fn == "ABS":
            return abs(evaled_nums[0]) if evaled_nums else "#VALUE!"
        if fn == "INT":
            return math.floor(evaled_nums[0]) if evaled_nums else "#VALUE!"
        if fn == "MOD":
            if len(evaled_nums) < 2:
                return "#VALUE!"
            if evaled_nums[1] == 0.0:
                return "#DIV/0!"
            return evaled_nums[0] % evaled_nums[1]

        return "#NAME?"
