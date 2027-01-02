# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import hashlib

EXPECTED_FIELDS = frozenset({"version", "name", "sql", "disables_foreign_keys"})


class TokenKind(Enum):
    IDENT = "ident"
    INT = "int"
    STRING = "string"
    DOUBLE_COLON = "::"
    COLON = ":"
    COMMA = ","
    SEMI = ";"
    EQ = "="
    AMP = "&"
    BANG = "!"
    HASH = "#"
    DOT = "."
    LT = "<"
    GT = ">"
    LBRACE = "{"
    RBRACE = "}"
    LBRACKET = "["
    RBRACKET = "]"
    LPAREN = "("
    RPAREN = ")"


class ParseError(Exception):
    pass


@dataclass(frozen=True)
class Token:
    kind: TokenKind
    value: str
    line: int


@dataclass(frozen=True)
class MigrationEntry:
    version: int
    name: str
    sql: str
    disables_foreign_keys: bool

    def canonical_digest(self) -> str:
        name_bytes = self.name.encode("utf-8")
        sql_bytes = self.sql.encode("utf-8")
        fk_byte = b"1" if self.disables_foreign_keys else b"0"
        hasher = hashlib.sha256()
        hasher.update(b"beamshift-migration-v1\x00")
        hasher.update(str(self.version).encode("ascii"))
        hasher.update(b"\x00")
        hasher.update(fk_byte)
        hasher.update(b"\x00")
        hasher.update(str(len(name_bytes)).encode("ascii"))
        hasher.update(b":")
        hasher.update(name_bytes)
        hasher.update(b"\x00")
        hasher.update(str(len(sql_bytes)).encode("ascii"))
        hasher.update(b":")
        hasher.update(sql_bytes)
        return hasher.hexdigest()


SINGLE_CHAR_TOKENS: dict[str, TokenKind] = {
    ":": TokenKind.COLON,
    ",": TokenKind.COMMA,
    ";": TokenKind.SEMI,
    "=": TokenKind.EQ,
    "&": TokenKind.AMP,
    "!": TokenKind.BANG,
    "#": TokenKind.HASH,
    ".": TokenKind.DOT,
    "<": TokenKind.LT,
    ">": TokenKind.GT,
    "{": TokenKind.LBRACE,
    "}": TokenKind.RBRACE,
    "[": TokenKind.LBRACKET,
    "]": TokenKind.RBRACKET,
    "(": TokenKind.LPAREN,
    ")": TokenKind.RPAREN,
}

SIMPLE_ESCAPES: dict[str, str] = {
    "n": "\n",
    "r": "\r",
    "t": "\t",
    "\\": "\\",
    '"': '"',
    "'": "'",
    "0": "\0",
}


def decode_rust_string(source: str, start: int, line: int) -> tuple[str, int, int]:
    idx = start + 1
    length = len(source)
    chars: list[str] = []
    cur_line = line
    while idx < length:
        ch = source[idx]
        if ch == '"':
            return "".join(chars), idx + 1, cur_line
        if ch == "\n":
            cur_line += 1
            chars.append(ch)
            idx += 1
            continue
        if ch != "\\":
            chars.append(ch)
            idx += 1
            continue
        idx += 1
        if idx >= length:
            raise ParseError(f"unterminated string escape at line {cur_line}")
        esc = source[idx]
        if esc == "\n":
            cur_line += 1
            idx += 1
            while idx < length and source[idx] in (" ", "\t", "\n", "\r"):
                if source[idx] == "\n":
                    cur_line += 1
                idx += 1
            continue
        if esc in SIMPLE_ESCAPES:
            chars.append(SIMPLE_ESCAPES[esc])
            idx += 1
            continue
        if esc == "x":
            if idx + 2 >= length:
                raise ParseError(f"incomplete \\x escape at line {cur_line}")
            try:
                codepoint = int(source[idx + 1 : idx + 3], 16)
            except ValueError as err:
                raise ParseError(f"invalid \\x escape at line {cur_line}") from err
            if codepoint > 0x7F:
                raise ParseError(f"out-of-range \\x escape at line {cur_line}")
            chars.append(chr(codepoint))
            idx += 3
            continue
        if esc == "u":
            if idx + 1 >= length or source[idx + 1] != "{":
                raise ParseError(f"expected '{{' after \\u at line {cur_line}")
            end_brace = source.find("}", idx + 2)
            if end_brace == -1:
                raise ParseError(f"unterminated \\u escape at line {cur_line}")
            raw_hex = source[idx + 2 : end_brace].replace("_", "")
            if not raw_hex or len(raw_hex) > 6:
                raise ParseError(f"invalid \\u escape length at line {cur_line}")
            try:
                chars.append(chr(int(raw_hex, 16)))
            except ValueError as err:
                raise ParseError(f"invalid \\u escape at line {cur_line}") from err
            idx = end_brace + 1
            continue
        raise ParseError(f"unsupported Rust string escape \\{esc} at line {cur_line}")
    raise ParseError(f"unterminated string literal starting at line {line}")


def decode_rust_raw_string(source: str, start: int, line: int) -> tuple[str, int, int] | None:
    length = len(source)
    if source[start] != "r":
        return None
    idx = start + 1
    hashes = 0
    while idx < length and source[idx] == "#":
        hashes += 1
        idx += 1
    if idx >= length or source[idx] != '"':
        return None
    content_start = idx + 1
    closing = '"' + ("#" * hashes)
    end_idx = source.find(closing, content_start)
    if end_idx == -1:
        raise ParseError(f"unterminated raw string literal starting at line {line}")
    value = source[content_start:end_idx]
    return value, end_idx + len(closing), line + value.count("\n")


def tokenize_rust(source: str) -> list[Token]:
    normalized = source.replace("\r\n", "\n")
    tokens: list[Token] = []
    idx = 0
    line = 1
    length = len(normalized)
    while idx < length:
        ch = normalized[idx]
        if ch in (" ", "\t", "\r"):
            idx += 1
            continue
        if ch == "\n":
            line += 1
            idx += 1
            continue
        if ch == "/" and idx + 1 < length and normalized[idx + 1] == "/":
            newline = normalized.find("\n", idx + 2)
            if newline == -1:
                break
            idx = newline + 1
            line += 1
            continue
        if ch == "/" and idx + 1 < length and normalized[idx + 1] == "*":
            depth = 1
            idx += 2
            while idx < length and depth > 0:
                if normalized[idx] == "\n":
                    line += 1
                    idx += 1
                elif normalized[idx : idx + 2] == "/*":
                    depth += 1
                    idx += 2
                elif normalized[idx : idx + 2] == "*/":
                    depth -= 1
                    idx += 2
                else:
                    idx += 1
            if depth != 0:
                raise ParseError(f"unterminated block comment at line {line}")
            continue
        if ch == '"':
            value, next_idx, next_line = decode_rust_string(normalized, idx, line)
            tokens.append(Token(TokenKind.STRING, value, line))
            idx, line = next_idx, next_line
            continue
        if ch == "r":
            raw_res = decode_rust_raw_string(normalized, idx, line)
            if raw_res is not None:
                value, next_idx, next_line = raw_res
                tokens.append(Token(TokenKind.STRING, value, line))
                idx, line = next_idx, next_line
                continue
        if ch == ":" and idx + 1 < length and normalized[idx + 1] == ":":
            tokens.append(Token(TokenKind.DOUBLE_COLON, "::", line))
            idx += 2
            continue
        if ch in SINGLE_CHAR_TOKENS:
            tokens.append(Token(SINGLE_CHAR_TOKENS[ch], ch, line))
            idx += 1
            continue
        if ch.isalpha() or ch == "_":
            start = idx
            idx += 1
            while idx < length and (normalized[idx].isalnum() or normalized[idx] == "_"):
                idx += 1
            tokens.append(Token(TokenKind.IDENT, normalized[start:idx], line))
            continue
        if ch.isdigit():
            start = idx
            idx += 1
            while idx < length and (normalized[idx].isdigit() or normalized[idx] == "_"):
                idx += 1
            digits = normalized[start:idx].replace("_", "")
            suffix_start = idx
            while idx < length and (normalized[idx].isalnum() or normalized[idx] == "_"):
                idx += 1
            suffix = normalized[suffix_start:idx]
            if suffix not in ("", "u32"):
                raise ParseError(f"unsupported integer literal suffix {suffix!r} at line {line}")
            tokens.append(Token(TokenKind.INT, digits, line))
            continue
        raise ParseError(f"unexpected character {ch!r} at line {line}")
    return tokens


class MigrationsParser:
    def __init__(self, tokens: list[Token]) -> None:
        self._tokens = tokens
        self._pos = 0

    def _peek(self, offset: int = 0) -> Token | None:
        target = self._pos + offset
        return self._tokens[target] if 0 <= target < len(self._tokens) else None

    def _expect(self, kind: TokenKind) -> Token:
        token = self._peek()
        if token is None:
            raise ParseError(f"unexpected end of file; expected {kind.value}")
        if token.kind is not kind:
            raise ParseError(
                f"expected {kind.value} at line {token.line}, got {token.kind.value} ({token.value!r})"
            )
        self._pos += 1
        return token

    def _expect_ident(self, expected: str) -> Token:
        token = self._expect(TokenKind.IDENT)
        if token.value != expected:
            raise ParseError(f"expected `{expected}` at line {token.line}, got {token.value!r}")
        return token

    def _parse_use_group(self) -> None:
        self._expect(TokenKind.LBRACE)
        while (tok := self._peek()) is not None and tok.kind is not TokenKind.RBRACE:
            self._parse_use_tree()
            if (sep := self._peek()) is not None and sep.kind is TokenKind.COMMA:
                self._pos += 1
            else:
                break
        self._expect(TokenKind.RBRACE)

    def _parse_use_tree(self) -> None:
        tok = self._peek()
        if tok is None:
            raise ParseError("unexpected end of file while parsing use item")
        if tok.kind is TokenKind.DOUBLE_COLON:
            self._pos += 1
            tok = self._peek()
            if tok is None:
                raise ParseError("unexpected end of file after '::' in use item")
        if tok.kind is TokenKind.LBRACE:
            self._parse_use_group()
            return
        self._expect(TokenKind.IDENT)
        while (next_tok := self._peek()) is not None:
            if next_tok.kind is TokenKind.DOUBLE_COLON:
                self._pos += 1
                after = self._peek()
                if after is None:
                    raise ParseError("unexpected end of file after '::' in use item")
                if after.kind is TokenKind.LBRACE:
                    self._parse_use_group()
                    return
                self._expect(TokenKind.IDENT)
            elif next_tok.kind is TokenKind.IDENT and next_tok.value == "as":
                self._pos += 1
                self._expect(TokenKind.IDENT)
                return
            else:
                return

    def _parse_use_item(self) -> None:
        self._expect_ident("use")
        self._parse_use_tree()
        self._expect(TokenKind.SEMI)

    def _parse_path(self) -> list[str]:
        parts = [self._expect(TokenKind.IDENT).value]
        while (tok := self._peek()) is not None and tok.kind is TokenKind.DOUBLE_COLON:
            self._pos += 1
            parts.append(self._expect(TokenKind.IDENT).value)
        return parts

    def _parse_string_expr(self) -> str:
        tok = self._peek()
        if tok is None:
            raise ParseError("unexpected end of file while parsing string expression")
        if tok.kind is TokenKind.STRING:
            self._pos += 1
            return tok.value
        if tok.kind is TokenKind.IDENT and tok.value == "concat":
            self._pos += 1
            self._expect(TokenKind.BANG)
            self._expect(TokenKind.LPAREN)
            pieces: list[str] = []
            while (next_tok := self._peek()) is not None and next_tok.kind is not TokenKind.RPAREN:
                pieces.append(self._parse_string_expr())
                if (sep := self._peek()) is not None and sep.kind is TokenKind.COMMA:
                    self._pos += 1
                else:
                    break
            self._expect(TokenKind.RPAREN)
            return "".join(pieces)
        raise ParseError(f"expected string literal at line {tok.line}, got {tok.value!r}")

    def _parse_version_expr(self) -> int:
        path = self._parse_path()
        if len(path) < 2 or path[-2:] != ["SchemaVersion", "new"]:
            raise ParseError(f"expected SchemaVersion::new(...), got {'::'.join(path)}")
        self._expect(TokenKind.LPAREN)
        int_tok = self._expect(TokenKind.INT)
        self._expect(TokenKind.RPAREN)
        return int(int_tok.value)

    def _parse_bool_expr(self) -> bool:
        tok = self._expect(TokenKind.IDENT)
        if tok.value == "true":
            return True
        if tok.value == "false":
            return False
        raise ParseError(f"expected bool literal at line {tok.line}, got {tok.value!r}")

    def _parse_migration_struct(self) -> MigrationEntry:
        first_tok = self._peek()
        struct_line = first_tok.line if first_tok is not None else 0
        path = self._parse_path()
        if path[-1] != "Migration":
            raise ParseError(f"expected Migration struct at line {struct_line}, got {'::'.join(path)}")
        self._expect(TokenKind.LBRACE)
        version: int | None = None
        name: str | None = None
        sql: str | None = None
        disables_foreign_keys: bool | None = None
        seen_fields: set[str] = set()
        while (tok := self._peek()) is not None and tok.kind is not TokenKind.RBRACE:
            field_tok = self._expect(TokenKind.IDENT)
            field_name = field_tok.value
            if field_name not in EXPECTED_FIELDS:
                raise ParseError(f"unknown Migration field {field_name!r} at line {field_tok.line}")
            if field_name in seen_fields:
                raise ParseError(f"duplicate Migration field {field_name!r} at line {field_tok.line}")
            seen_fields.add(field_name)
            self._expect(TokenKind.COLON)
            if field_name == "version":
                version = self._parse_version_expr()
            elif field_name == "name":
                name = self._parse_string_expr()
            elif field_name == "sql":
                sql = self._parse_string_expr()
            elif field_name == "disables_foreign_keys":
                disables_foreign_keys = self._parse_bool_expr()
            if (sep := self._peek()) is not None and sep.kind is TokenKind.COMMA:
                self._pos += 1
            else:
                break
        self._expect(TokenKind.RBRACE)
        if version is None or name is None or sql is None or disables_foreign_keys is None:
            missing = sorted(EXPECTED_FIELDS - seen_fields)
            raise ParseError(f"Migration at line {struct_line} missing field(s): {', '.join(missing)}")
        return MigrationEntry(version=version, name=name, sql=sql, disables_foreign_keys=disables_foreign_keys)

    def _parse_const_header(self, expected_name: str | None) -> str:
        while (tok := self._peek()) is not None:
            if tok.kind is TokenKind.IDENT and tok.value == "use":
                self._parse_use_item()
                continue
            if tok.kind is TokenKind.HASH:
                raise ParseError(f"attributes are not allowed in migration files (found '#' at line {tok.line})")
            break
        tok = self._peek()
        if tok is None:
            raise ParseError("could not find top-level `pub const` migration declaration")
        if not (tok.kind is TokenKind.IDENT and tok.value == "pub"):
            raise ParseError(f"expected top-level `use` or `pub const` at line {tok.line}, got {tok.value!r}")
        self._expect_ident("pub")
        self._expect_ident("const")
        const_name = self._expect_ident(expected_name).value if expected_name is not None else self._expect(TokenKind.IDENT).value
        self._expect(TokenKind.COLON)
        return const_name

    def _ensure_eof(self, label: str) -> None:
        trailing = self._peek()
        if trailing is not None:
            raise ParseError(f"unexpected trailing token {trailing.value!r} at line {trailing.line} after `{label}` declaration")

    def parse_migrations_const(self) -> tuple[MigrationEntry, ...]:
        self._parse_const_header("MIGRATIONS")
        self._expect(TokenKind.AMP)
        self._expect(TokenKind.LBRACKET)
        type_path = self._parse_path()
        if type_path[-1] != "Migration":
            raise ParseError(f"expected `&[Migration]` slice type for MIGRATIONS, got `&[{'::'.join(type_path)}]`")
        self._expect(TokenKind.RBRACKET)
        self._expect(TokenKind.EQ)
        self._expect(TokenKind.AMP)
        self._expect(TokenKind.LBRACKET)
        entries: list[MigrationEntry] = []
        while (cur := self._peek()) is not None and cur.kind is not TokenKind.RBRACKET:
            entries.append(self._parse_migration_struct())
            if (sep := self._peek()) is not None and sep.kind is TokenKind.COMMA:
                self._pos += 1
            else:
                break
        self._expect(TokenKind.RBRACKET)
        self._expect(TokenKind.SEMI)
        self._ensure_eof("MIGRATIONS")
        return tuple(entries)

    def parse_forward_migration_const(self) -> MigrationEntry:
        const_name = self._parse_const_header(None)
        type_path = self._parse_path()
        if type_path[-1] != "Migration":
            raise ParseError(f"expected `Migration` type for {const_name}, got `{'::'.join(type_path)}`")
        self._expect(TokenKind.EQ)
        entry = self._parse_migration_struct()
        self._expect(TokenKind.SEMI)
        self._ensure_eof(const_name)
        return entry


def parse_migrations_source(source: str) -> tuple[MigrationEntry, ...]:
    return MigrationsParser(tokenize_rust(source)).parse_migrations_const()


def parse_forward_migration_source(source: str) -> MigrationEntry:
    return MigrationsParser(tokenize_rust(source)).parse_forward_migration_const()
