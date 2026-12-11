"""Zero-dependency Parrot S-Expr 1.0 (L0 DATA_ONLY) codec for Wire 1.0 `+datum`.

Implements strict pure-data S-Expression parsing and canonical rendering:
- No `eval`, no code execution, no datum labels (`#0=` / `#0#`)
- Configurable max nesting depth (default 64) and max payload bytes (default 1 MiB)
- Supports booleans (`#t`/`#f`), integers, floats, exact rationals (`Fraction`),
  UTF-8 strings with escapes, symbols (`Symbol`), proper lists / dotted pairs (`Pair`),
  vectors (`Vector`), bytevectors (`bytes` / `#vu8(...)`), `;` line comments, and
  nested `#| ... |#` block comments.
"""

from __future__ import annotations

from dataclasses import dataclass
from fractions import Fraction
from typing import Any

MAX_DEPTH = 64
MAX_PAYLOAD_BYTES = (1024 * 1024) - 28


class SExprError(ValueError):
    """Raised on malformed S-Expr 1.0 input or L0 security limit violation."""


@dataclass(frozen=True)
class Symbol:
    name: str

    def __str__(self) -> str:
        return self.name


@dataclass(frozen=True)
class Pair:
    car: Any
    cdr: Any


@dataclass(frozen=True)
class Vector:
    items: tuple[Any, ...]


def is_datum_type_key(type_key: str) -> bool:
    return type_key.endswith("+datum")


def strip_datum_suffix(type_key: str) -> str:
    return type_key[:-6] if type_key.endswith("+datum") else type_key


def _is_delim(ch: str) -> bool:
    return ch.isspace() or ch in "()[]\";"


class _Parser:
    def __init__(self, text: str, max_depth: int) -> None:
        self.text = text
        self.n = len(text)
        self.pos = 0
        self.max_depth = max_depth

    def skip_ws(self) -> None:
        while self.pos < self.n:
            ch = self.text[self.pos]
            if ch.isspace():
                self.pos += 1
            elif ch == ";":
                while self.pos < self.n and self.text[self.pos] != "\n":
                    self.pos += 1
            elif ch == "#" and self.pos + 1 < self.n and self.text[self.pos + 1] == "|":
                self._skip_block_comment()
            else:
                break

    def _skip_block_comment(self) -> None:
        self.pos += 2
        depth = 1
        while self.pos < self.n and depth > 0:
            if self.text[self.pos] == "#" and self.pos + 1 < self.n and self.text[self.pos + 1] == "|":
                depth += 1
                self.pos += 2
            elif self.text[self.pos] == "|" and self.pos + 1 < self.n and self.text[self.pos + 1] == "#":
                depth -= 1
                self.pos += 2
            else:
                self.pos += 1
        if depth != 0:
            raise SExprError("Unterminated #| ... |# block comment")

    def read_datum(self, depth: int = 0) -> Any:
        if depth > self.max_depth:
            raise SExprError(f"S-Expr nesting exceeds max depth {self.max_depth}")
        self.skip_ws()
        if self.pos >= self.n:
            raise SExprError("Unexpected end of input")
        ch = self.text[self.pos]
        if ch in "([":
            return self._read_list(depth + 1, ")" if ch == "(" else "]")
        if ch == '"':
            return self._read_string()
        if ch == "#":
            return self._read_hash(depth)
        if ch in ")]":
            raise SExprError(f"Unexpected closing delimiter {ch!r}")
        return self._read_atom()

    def _read_list(self, depth: int, closer: str) -> Any:
        self.pos += 1  # consume opener
        items: list[Any] = []
        tail: Any = None
        dotted = False
        while True:
            self.skip_ws()
            if self.pos >= self.n:
                raise SExprError(f"Unterminated list, expected {closer!r}")
            if self.text[self.pos] == closer:
                self.pos += 1
                break
            if (
                self.text[self.pos] == "."
                and (self.pos + 1 >= self.n or _is_delim(self.text[self.pos + 1]))
            ):
                if not items:
                    raise SExprError("Unexpected '.' at start of list")
                self.pos += 1
                tail = self.read_datum(depth)
                dotted = True
                self.skip_ws()
                if self.pos >= self.n or self.text[self.pos] != closer:
                    raise SExprError("Expected closing delimiter after dotted tail")
                self.pos += 1
                break
            items.append(self.read_datum(depth))

        if dotted:
            if len(items) == 1:
                return Pair(items[0], tail)
            acc: Any = tail
            for item in reversed(items):
                acc = Pair(item, acc)
            return acc
        return items

    def _read_string(self) -> str:
        self.pos += 1  # consume opening "
        out: list[str] = []
        while self.pos < self.n:
            ch = self.text[self.pos]
            if ch == '"':
                self.pos += 1
                return "".join(out)
            if ch == "\\":
                self.pos += 1
                if self.pos >= self.n:
                    raise SExprError("Unterminated escape in string")
                esc = self.text[self.pos]
                self.pos += 1
                if esc == "n":
                    out.append("\n")
                elif esc == "r":
                    out.append("\r")
                elif esc == "t":
                    out.append("\t")
                elif esc in ('"', "\\"):
                    out.append(esc)
                else:
                    raise SExprError(f"Unsupported string escape \\{esc}")
            else:
                out.append(ch)
                self.pos += 1
        raise SExprError("Unterminated string literal")

    def _read_hash(self, depth: int) -> Any:
        self.pos += 1  # consume #
        if self.pos >= self.n:
            raise SExprError("Unexpected EOF after '#'")
        if self.text[self.pos].isdigit():
            raise SExprError("Datum labels (#n= / #n#) are forbidden in Parrot S-Expr 1.0")
        if self.text.startswith("vu8(", self.pos):
            self.pos += 4
            raw = bytearray()
            while True:
                self.skip_ws()
                if self.pos >= self.n:
                    raise SExprError("Unterminated #vu8(...) bytevector")
                if self.text[self.pos] == ")":
                    self.pos += 1
                    return bytes(raw)
                val = self.read_datum(depth + 1)
                if not isinstance(val, int) or isinstance(val, bool) or not (0 <= val <= 255):
                    raise SExprError(f"Bytevector element out of 0..255 range: {val!r}")
                raw.append(val)
        if self.text[self.pos] == "(":
            items = self._read_list(depth + 1, ")")
            if not isinstance(items, list):
                raise SExprError("Dotted pair is not valid inside vector")
            return Vector(tuple(items))
        start = self.pos
        while self.pos < self.n and not _is_delim(self.text[self.pos]):
            self.pos += 1
        tok = self.text[start : self.pos].lower()
        if tok in ("t", "true"):
            return True
        if tok in ("f", "false"):
            return False
        raise SExprError(f"Unsupported # syntax: #{tok}")

    def _read_atom(self) -> Any:
        start = self.pos
        while self.pos < self.n and not _is_delim(self.text[self.pos]):
            self.pos += 1
        tok = self.text[start : self.pos]
        if not tok:
            raise SExprError("Empty atom")
        # Exact rational p/q
        if "/" in tok and tok.count("/") == 1:
            num_s, den_s = tok.split("/", 1)
            try:
                num = int(num_s, 10)
                den = int(den_s, 10)
                if den <= 0:
                    raise SExprError(f"Invalid rational denominator: {tok}")
                return Fraction(num, den)
            except ValueError:
                pass
        # Integer
        try:
            return int(tok, 10)
        except ValueError:
            pass
        # Float
        if any(c in tok for c in (".", "e", "E")):
            try:
                return float(tok)
            except ValueError:
                pass
        return Symbol(tok)


def loads(data: str | bytes, *, max_depth: int = MAX_DEPTH, max_bytes: int = MAX_PAYLOAD_BYTES) -> Any:
    """Parse a single Parrot S-Expr 1.0 datum without code evaluation."""
    if isinstance(data, bytes):
        if len(data) > max_bytes:
            raise SExprError(f"Payload exceeds {max_bytes} bytes")
        text = data.decode("utf-8")
    else:
        raw = data.encode("utf-8")
        if len(raw) > max_bytes:
            raise SExprError(f"Payload exceeds {max_bytes} bytes")
        text = data
    parser = _Parser(text, max_depth)
    val = parser.read_datum(0)
    parser.skip_ws()
    if parser.pos < parser.n:
        raise SExprError("Trailing tokens after datum")
    return val


def is_alist(value: Any) -> bool:
    return (
        isinstance(value, list)
        and len(value) > 0
        and all(isinstance(e, Pair) and isinstance(e.car, (Symbol, str)) for e in value)
    )


def to_python(value: Any) -> Any:
    """Convert parsed S-Expr datums into plain Python dicts/lists/primitives."""
    if isinstance(value, Symbol):
        return None if value.name == "null" else value.name
    if isinstance(value, Vector):
        return [to_python(x) for x in value.items]
    if isinstance(value, Pair):
        return (to_python(value.car), to_python(value.cdr))
    if isinstance(value, list):
        if is_alist(value):
            out: dict[str, Any] = {}
            for pair in value:
                key = pair.car.name if isinstance(pair.car, Symbol) else pair.car
                out[key] = to_python(pair.cdr)
            return out
        return [to_python(x) for x in value]
    return value


def _escape_string(s: str) -> str:
    return (
        s.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )


def dumps(value: Any, *, depth: int = 0, max_depth: int = MAX_DEPTH) -> str:
    """Render Python or S-Expr values into canonical Parrot S-Expr 1.0 text."""
    if depth > max_depth:
        raise SExprError(f"S-Expr nesting exceeds max depth {max_depth}")
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "#t" if value else "#f"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        return repr(value)
    if isinstance(value, Fraction):
        return f"{value.numerator}/{value.denominator}"
    if isinstance(value, str):
        return f'"{_escape_string(value)}"'
    if isinstance(value, Symbol):
        return value.name
    if isinstance(value, (bytes, bytearray)):
        inner = " ".join(str(b) for b in value)
        return f"#vu8({inner})"
    if isinstance(value, Vector):
        inner = " ".join(dumps(x, depth=depth + 1, max_depth=max_depth) for x in value.items)
        return f"#({inner})"
    if isinstance(value, Pair):
        return f"({dumps(value.car, depth=depth + 1, max_depth=max_depth)} . {dumps(value.cdr, depth=depth + 1, max_depth=max_depth)})"
    if isinstance(value, dict):
        entries = []
        for k, v in value.items():
            k_str = k.name if isinstance(k, Symbol) else str(k)
            key_repr = k_str if k_str and not any(_is_delim(c) for c in k_str) else f'"{_escape_string(k_str)}"'
            entries.append(f"({key_repr} . {dumps(v, depth=depth + 1, max_depth=max_depth)})")
        return "(" + " ".join(entries) + ")"
    if isinstance(value, (list, tuple)):
        inner = " ".join(dumps(x, depth=depth + 1, max_depth=max_depth) for x in value)
        return f"({inner})"
    raise SExprError(f"Unsupported S-Expr value type: {type(value).__name__}")
