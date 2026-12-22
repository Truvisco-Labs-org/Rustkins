#!/usr/bin/env python3
"""Translate Jenkins declarative pipelines into Rustkins job definitions.

Usage:
  python3 scripts/import_jenkins.py translate <Jenkinsfile> <job-name> \
      [--repo URL] [--branch NAME] [--git-credential ID] --out job.json

The translator covers the Groovy subset used by the Jenkinsfiles in this
repository: stages, parallel, matrix, when conditions, environment,
parameters, post actions, sh/echo, git checkout, dir, withCredentials,
sshagent, withEnv, timeout, retry, stash/unstash, archiveArtifacts, and
common script blocks with if/for/def.
"""

from __future__ import annotations

import argparse
import html
import json
import re
import shlex
import shutil
import subprocess
import sys
import textwrap
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any


class TranslationError(Exception):
    pass


# ---------------------------------------------------------------------------
# Lexer
# ---------------------------------------------------------------------------


@dataclass
class Token:
    kind: str  # id, str, num, op, nl, eof
    value: Any
    line: int = 0

    def text(self) -> str:
        if self.kind == "str":
            return render_string_token(self)
        return str(self.value)


def lex(src: str) -> list[Token]:
    tokens: list[Token] = []
    i = 0
    n = len(src)
    line = 1
    while i < n:
        c = src[i]
        if c == "\n":
            tokens.append(Token("nl", "\n", line))
            line += 1
            i += 1
            continue
        if c in " \t\r":
            i += 1
            continue
        if src.startswith("//", i):
            j = src.find("\n", i)
            if j < 0:
                break
            i = j
            continue
        if src.startswith("/*", i):
            j = src.find("*/", i + 2)
            end = n if j < 0 else j + 2
            line += src.count("\n", i, end)
            i = end
            continue
        if src.startswith("'''", i) or src.startswith('"""', i):
            quote = src[i : i + 3]
            kind = "ts" if quote == "'''" else "td"
            j = i + 3
            while j < n:
                if src[j] == "\\":
                    j += 2
                    continue
                if src.startswith(quote, j):
                    break
                j += 1
            raw = src[i + 3 : j]
            tokens.append(Token("str", (kind, raw), line))
            line += raw.count("\n")
            i = j + 3
            continue
        if c in "'\"":
            kind = "s" if c == "'" else "d"
            j = i + 1
            while j < n:
                if src[j] == "\\":
                    j += 2
                    continue
                if src[j] == c:
                    break
                if src[j] == "\n":
                    line += 1
                j += 1
            raw = src[i + 1 : j]
            tokens.append(Token("str", (kind, raw), line))
            line += raw.count("\n")
            i = j + 1
            continue
        if c.isalpha() or c == "_":
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] == "_"):
                j += 1
            tokens.append(Token("id", src[i:j], line))
            i = j
            continue
        if c.isdigit():
            j = i + 1
            while j < n and (src[j].isdigit() or src[j] == "."):
                j += 1
            tokens.append(Token("num", src[i:j], line))
            i = j
            continue
        # multi-character operators
        matched = None
        for op in ("==", "!=", ">=", "<=", "&&", "||", "?.", "?:", "+=", "-=", "->", "++", "--", ".."):
            if src.startswith(op, i):
                matched = op
                break
        if matched:
            tokens.append(Token("op", matched, line))
            i += len(matched)
            continue
        tokens.append(Token("op", c, line))
        i += 1
    tokens.append(Token("eof", "", line))
    return tokens


def render_string_token(tok: Token) -> str:
    kind, raw = tok.value
    if kind == "s":
        return "'" + raw + "'"
    if kind == "d":
        return '"' + raw + '"'
    if kind == "ts":
        return "'''" + raw + "'''"
    return '"""' + raw + '"""'


# ---------------------------------------------------------------------------
# Parser
# ---------------------------------------------------------------------------


@dataclass
class Args:
    positional: list[Any] = field(default_factory=list)
    named: dict[str, Any] = field(default_factory=dict)


@dataclass
class Call:
    name: str
    args: Args
    body: list[Any] | None
    line: int = 0


@dataclass
class Assign:
    target: str
    value: Any
    line: int = 0


@dataclass
class Def:
    name: str
    value: Any
    line: int = 0


@dataclass
class FuncDef:
    name: str
    params: list[str]
    body: list[Any]
    line: int = 0


@dataclass
class If:
    cond_tokens: list[Token]
    then_body: list[Any]
    else_body: list[Any]
    line: int = 0


@dataclass
class For:
    var: str
    iter_tokens: list[Token]
    body: list[Any]
    line: int = 0


@dataclass
class Try:
    body: list[Any]
    catches: list[list[Any]]
    line: int = 0


@dataclass
class Return:
    value_tokens: list[Token]
    line: int = 0


@dataclass
class RawStmt:
    tokens: list[Token]
    line: int = 0


@dataclass
class StrExpr:
    kind: str
    raw: str


@dataclass
class IdentExpr:
    name: str


@dataclass
class ListExpr:
    items: list[Any]


@dataclass
class MapExpr:
    pairs: dict[str, Any]


@dataclass
class CallExpr:
    name: str
    args: Args


@dataclass
class RawExpr:
    tokens: list[Token]


@dataclass
class LiteralExpr:
    value: Any


class Parser:
    def __init__(self, tokens: list[Token]):
        self.toks = tokens
        self.i = 0

    def peek(self, off: int = 0, skip_nl: bool = False) -> Token:
        j = self.i
        if skip_nl:
            while j < len(self.toks) and self.toks[j].kind == "nl":
                j += 1
        j += off
        if skip_nl:
            while j < len(self.toks) and self.toks[j].kind == "nl":
                j += 1
        return self.toks[min(j, len(self.toks) - 1)]

    def next(self, skip_nl: bool = False) -> Token:
        if skip_nl:
            self.skip_nl()
        tok = self.toks[self.i]
        if self.i < len(self.toks) - 1:
            self.i += 1
        return tok

    def skip_nl(self) -> None:
        while self.toks[self.i].kind in ("nl",) or (self.toks[self.i].kind == "op" and self.toks[self.i].value == ";"):
            self.i += 1

    def at(self, value: str) -> bool:
        tok = self.peek()
        return tok.kind in ("id", "op") and tok.value == value

    def consume(self, value: str) -> None:
        tok = self.next()
        if tok.value != value:
            raise TranslationError(f"line {tok.line}: expected {value!r}, got {tok.value!r}")

    def skip_balanced(self, open_ch: str, close_ch: str) -> list[Token]:
        self.consume(open_ch)
        depth = 1
        out: list[Token] = []
        while self.i < len(self.toks):
            tok = self.next()
            if tok.kind == "op" and tok.value == open_ch:
                depth += 1
            elif tok.kind == "op" and tok.value == close_ch:
                depth -= 1
                if depth == 0:
                    return out
            out.append(tok)
        raise TranslationError(f"unbalanced {open_ch}{close_ch}")

    def parse_program(self) -> list[Any]:
        stmts = []
        while True:
            self.skip_nl()
            if self.peek().kind == "eof":
                break
            stmts.append(self.parse_stmt())
        return stmts

    def parse_block(self) -> list[Any]:
        if self.peek().kind == "nl" or self.at("{"):
            self.skip_nl()
        self.consume("{")
        stmts = []
        while True:
            self.skip_nl()
            if self.peek().kind == "eof":
                raise TranslationError("unterminated block")
            if self.at("}"):
                self.next()
                return stmts
            stmts.append(self.parse_stmt())

    def collect_statement_tokens(self) -> list[Token]:
        """Collect tokens of an expression/statement until newline at depth 0."""
        out: list[Token] = []
        depth = 0
        while self.i < len(self.toks):
            tok = self.peek()
            if tok.kind == "eof":
                break
            if depth == 0 and tok.kind == "nl":
                break
            if depth == 0 and tok.kind == "op" and tok.value in (";", "}"):
                break
            if tok.kind == "op" and tok.value in ("(", "[", "{"):
                depth += 1
            elif tok.kind == "op" and tok.value in (")", "]", "}"):
                if depth == 0:
                    break
                depth -= 1
            out.append(self.next())
        return out

    def parse_stmt(self) -> Any:
        self.skip_nl()
        tok = self.peek()
        if tok.kind == "id" and tok.value == "if":
            return self.parse_if()
        if tok.kind == "id" and tok.value == "for":
            return self.parse_for()
        if tok.kind == "id" and tok.value == "try":
            return self.parse_try()
        if tok.kind == "id" and tok.value == "return":
            line = tok.line
            self.next()
            toks = self.collect_statement_tokens()
            return Return(toks, line)
        if tok.kind == "id" and tok.value in ("def", "final"):
            line = tok.line
            self.next()
            name_tok = self.next()
            if name_tok.kind != "id":
                raise TranslationError(f"line {line}: expected name after def")
            # function definition?
            if self.peek().kind == "op" and self.peek().value == "(":
                params: list[str] = []
                param_toks = self.skip_balanced("(", ")")
                # split by commas, take last identifier of each part
                for part in split_top_tokens(param_toks, ","):
                    ids = [t for t in part if t.kind == "id"]
                    if ids:
                        params.append(ids[-1].value)
                self.skip_nl()
                if self.peek().kind == "op" and self.peek().value == "{":
                    body = self.parse_block()
                    return FuncDef(name_tok.value, params, body, line)
                return FuncDef(name_tok.value, params, [], line)
            if self.peek().kind == "op" and self.peek().value == "=":
                self.next()
                toks = self.collect_statement_tokens()
                return Def(name_tok.value, expr_from_tokens(toks), line)
            # multi def or bare; skip rest
            toks = self.collect_statement_tokens()
            return Def(name_tok.value, RawExpr(toks), line)

        # assignment vs call
        save = self.i
        stmt_toks = self.collect_statement_tokens()
        if not stmt_toks:
            # unexpected token such as '}'
            self.next()
            return RawStmt([], tok.line)
        # reset and inspect
        self.i = save
        eq_idx = top_level_index(stmt_toks, "=")
        # make sure it is not == etc (lexer emits '==' separately)
        if eq_idx > 0:
            lhs = stmt_toks[:eq_idx]
            rhs = stmt_toks[eq_idx + 1 :]
            lhs_text = "".join(t.text() for t in lhs).strip()
            if re.fullmatch(r"[A-Za-z_][\w.\[\]'\"-]*", lhs_text):
                self.collect_statement_tokens()  # consume statement
                return Assign(lhs_text, expr_from_tokens(rhs), tok.line)
        # otherwise parse a call statement from current position
        return self.parse_call_had_tokens(stmt_toks)

    def parse_call_had_tokens(self, stmt_toks: list[Token]) -> Any:
        # We have already peeked the statement tokens but not consumed. Build from them.
        line = stmt_toks[0].line if stmt_toks else 0
        # Parse leading identifier (allowing dotted chain for method calls like env.trim())
        first = stmt_toks[0]
        if first.kind != "id":
            self.collect_statement_tokens()
            return RawStmt(stmt_toks, line)
        # Advance parser by consuming exactly stmt_toks
        self.collect_statement_tokens()
        name = first.value
        rest = stmt_toks[1:]
        body = None
        # Plain expression statements (e.g. params.X && env.Y), not calls.
        if rest and rest[0].kind == "op" and rest[0].value in (
            ".", "?.", "[", "&&", "||", "==", "!=", "<", ">", "<=", ">=", "+", "-", "*", "/", "?", "?:",
        ):
            return RawStmt(stmt_toks, line)
        args = Args()
        if rest and rest[0].kind == "op" and rest[0].value == "(":
            close = matching_close_index(rest, 0, "(", ")")
            if close < 0:
                raise TranslationError(f"line {line}: unbalanced call args for {name}")
            inner = rest[1:close]
            args = parse_args_tokens(inner)
            tail = rest[close + 1 :]
            if tail and tail[0].kind == "op" and tail[0].value == "{":
                body = statements_from_brace_tokens(tail)
            elif tail:
                # An expression using the call result, e.g. sh(...) == 0
                return RawStmt(stmt_toks, line)
        elif rest and rest[0].kind == "op" and rest[0].value == "{":
            body = statements_from_brace_tokens(rest)
        else:
            args = parse_args_tokens(rest)
        return Call(name, args, body, line)

    def parse_if(self) -> If:
        line = self.peek().line
        self.next()  # if
        self.skip_nl()
        cond_toks = self.skip_balanced("(", ")")
        self.skip_nl()
        if self.at("{"):
            then_body = self.parse_block()
        else:
            then_body = [self.parse_stmt()]
        else_body: list[Any] = []
        save = self.i
        self.skip_nl()
        if self.at("else"):
            self.next()
            self.skip_nl()
            if self.at("if"):
                else_body = [self.parse_if()]
            elif self.at("{"):
                else_body = self.parse_block()
            else:
                else_body = [self.parse_stmt()]
        elif self.peek().kind == "nl" or self.at("}"):
            self.i = save
        else:
            self.i = save
        return If(cond_toks, then_body, else_body, line)

    def parse_for(self) -> For:
        line = self.peek().line
        self.next()
        self.skip_nl()
        header = self.skip_balanced("(", ")")
        var = None
        sep_idx = None
        for idx, tok in enumerate(header):
            if tok.kind == "id" and tok.value == "in":
                sep_idx = idx
                break
        if sep_idx is None:
            for idx, tok in enumerate(header):
                if tok.kind == "op" and tok.value == ":":
                    sep_idx = idx
                    break
        if sep_idx is None:
            raise TranslationError(f"line {line}: unsupported for loop")
        for tok in header[:sep_idx]:
            if tok.kind == "id" and tok.value not in ("def", "final"):
                var = tok.value
        if var is None:
            raise TranslationError(f"line {line}: missing loop variable")
        iter_toks = header[sep_idx + 1 :]
        self.skip_nl()
        body = self.parse_block()
        return For(var, iter_toks, body, line)

    def parse_try(self) -> Try:
        line = self.peek().line
        self.next()
        self.skip_nl()
        body = self.parse_block()
        catches: list[list[Any]] = []
        while True:
            save = self.i
            self.skip_nl()
            if self.peek().kind == "id" and self.peek().value in ("catch", "finally"):
                kw = self.next().value
                self.skip_nl()
                if kw == "catch" and self.peek().kind == "op" and self.peek().value == "(":
                    self.skip_balanced("(", ")")
                self.skip_nl()
                if self.peek().kind == "op" and self.peek().value == "{":
                    catches.append(self.parse_block())
            else:
                self.i = save
                break
        return Try(body, catches, line)


def matching_close_index(toks: list[Token], start: int, open_ch: str, close_ch: str) -> int:
    depth = 0
    for i in range(start, len(toks)):
        tok = toks[i]
        if tok.kind == "op" and tok.value == open_ch:
            depth += 1
        elif tok.kind == "op" and tok.value == close_ch:
            depth -= 1
            if depth == 0:
                return i
    return -1


def top_level_index(toks: list[Token], value: str) -> int:
    depth = 0
    for idx, tok in enumerate(toks):
        if tok.kind == "op" and tok.value in ("(", "[", "{"):
            depth += 1
        elif tok.kind == "op" and tok.value in (")", "]", "}"):
            depth -= 1
        elif depth == 0 and tok.kind == "op" and tok.value == value:
            return idx
    return -1


def split_top_tokens(toks: list[Token], sep: str = ",") -> list[list[Token]]:
    parts: list[list[Token]] = []
    current: list[Token] = []
    depth = 0
    for tok in toks:
        if tok.kind == "op" and tok.value in ("(", "[", "{"):
            depth += 1
        elif tok.kind == "op" and tok.value in (")", "]", "}"):
            depth -= 1
        if depth == 0 and tok.kind == "op" and tok.value == sep:
            parts.append(current)
            current = []
        else:
            current.append(tok)
    if current or parts:
        parts.append(current)
    return [p for p in parts if any(t.kind != "nl" for t in p)]


def parse_args_tokens(toks: list[Token]) -> Args:
    args = Args()
    while toks and toks[0].kind == "nl":
        toks = toks[1:]
    while toks and toks[-1].kind == "nl":
        toks = toks[:-1]
    for part in split_top_tokens(toks, ","):
        while part and part[0].kind == "nl":
            part = part[1:]
        while part and part[-1].kind == "nl":
            part = part[:-1]
        if not part:
            continue
        colon = None
        depth = 0
        for idx, tok in enumerate(part):
            if tok.kind == "op" and tok.value in ("(", "[", "{"):
                depth += 1
            elif tok.kind == "op" and tok.value in (")", "]", "}"):
                depth -= 1
            elif depth == 0 and tok.kind == "op" and tok.value == ":":
                colon = idx
                break
        key_toks = [t for t in part[:colon] if t.kind != "nl"] if colon is not None else []
        if colon is not None and key_toks and all(t.kind in ("id", "str") for t in key_toks):
            key = key_toks[-1].value
            if isinstance(key, tuple):
                key = key[1]
            args.named[str(key)] = expr_from_tokens(part[colon + 1 :])
        else:
            args.positional.append(expr_from_tokens(part))
    return args


def expr_from_tokens(toks: list[Token]) -> Any:
    original = list(toks)
    while toks and toks[0].kind == "nl":
        toks = toks[1:]
    while toks and toks[-1].kind == "nl":
        toks = toks[:-1]
    if not toks:
        return RawExpr([])
    if len(toks) == 1:
        tok = toks[0]
        if tok.kind == "str":
            return StrExpr(tok.value[0], tok.value[1])
        if tok.kind == "id":
            if tok.value == "true":
                return LiteralExpr(True)
            if tok.value == "false":
                return LiteralExpr(False)
            if tok.value == "null":
                return LiteralExpr(None)
            return IdentExpr(tok.value)
        if tok.kind == "num":
            return LiteralExpr(tok.value)
    if toks[0].kind == "op" and toks[0].value == "[" and matching_close_index(toks, 0, "[", "]") == len(toks) - 1:
        inner = toks[1:-1]
        parts = split_top_tokens(inner, ",")
        if not parts:
            return ListExpr([])
        # map if all parts have top-level ':'
        pairs: dict[str, Any] = {}
        is_map = True
        for part in parts:
            colon = top_level_index(part, ":")
            if colon <= 0:
                is_map = False
                break
            key_tok = part[colon - 1]
            if key_tok.kind == "str":
                key = key_tok.value[1]
            elif key_tok.kind == "id":
                key = key_tok.value
            else:
                is_map = False
                break
            pairs[str(key)] = expr_from_tokens(part[colon + 1 :])
        if is_map:
            return MapExpr(pairs)
        return ListExpr([expr_from_tokens(p) for p in parts])
    # whole-token call expression
    if toks[0].kind == "id" and len(toks) >= 2 and toks[1].kind == "op" and toks[1].value == "(":
        close = matching_close_index(toks, 1, "(", ")")
        if close == len(toks) - 1:
            return CallExpr(toks[0].value, parse_args_tokens(toks[2:close]))
    # dotted identifier expression
    if all(t.kind == "id" or (t.kind == "op" and t.value == ".") for t in toks):
        text = "".join(t.text() for t in toks)
        if re.fullmatch(r"[A-Za-z_][\w.]*", text):
            return IdentExpr(text)
    return RawExpr(original)


def statements_from_brace_tokens(toks: list[Token]) -> list[Any]:
    # toks starts with '{' and ends with matching '}'
    inner = toks[1:-1]
    inner.append(Token("eof", ""))
    return Parser(inner).parse_program()


# ---------------------------------------------------------------------------
# String and condition conversion
# ---------------------------------------------------------------------------


def decode_escapes(raw: str) -> str:
    out = []
    i = 0
    n = len(raw)
    while i < n:
        c = raw[i]
        if c == "\\" and i + 1 < n:
            nxt = raw[i + 1]
            mapping = {"n": "\n", "t": "\t", "r": "\r", "\\": "\\", "'": "'", '"': '"', "$": "$"}
            if nxt in mapping:
                out.append(mapping[nxt])
            else:
                out.append("\\" + nxt)
            i += 2
        else:
            out.append(c)
            i += 1
    return "".join(out)


@dataclass
class TranslateCtx:
    job_name: str
    remote: str | None = None
    branch: str | None = None
    git_credential: str | None = None
    dir: str | None = None
    env: dict[str, str] = field(default_factory=dict)
    dynamic_env: list[str] = field(default_factory=list)
    credentials: list[dict[str, Any]] = field(default_factory=list)
    ssh_agent: list[str] = field(default_factory=list)
    when: list[str] = field(default_factory=list)
    timeout_secs: int | None = None
    retries: int = 0
    locals: dict[str, Any] = field(default_factory=dict)
    functions: dict[str, FuncDef] = field(default_factory=dict)
    constants: dict[str, Any] = field(default_factory=dict)
    artifacts: list[str] = field(default_factory=list)
    shared: dict[str, Any] = field(default_factory=dict)
    notes: list[str] = field(default_factory=list)

    def copy(self) -> "TranslateCtx":
        return replace(
            self,
            env=dict(self.env),
            dynamic_env=list(self.dynamic_env),
            credentials=[dict(c) for c in self.credentials],
            ssh_agent=list(self.ssh_agent),
            when=list(self.when),
            locals=dict(self.locals),
            notes=list(self.notes),
        )


def lookup_local(name: str, ctx: TranslateCtx) -> Any:
    if name in ctx.locals:
        return ctx.locals[name]
    if name in ctx.constants:
        return ctx.constants[name]
    return None


def eval_const_expr(expr: Any, ctx: TranslateCtx) -> Any:
    if isinstance(expr, StrExpr):
        if expr.kind in ("s", "ts"):
            return decode_escapes(expr.raw)
        return interpolate_to_shell(expr, ctx, for_echo=False, in_double_quote=False)
    if isinstance(expr, LiteralExpr):
        return expr.value
    if isinstance(expr, IdentExpr):
        value = lookup_local(expr.name, ctx)
        if value is not None:
            return value
        if expr.name in ("params", "env", "scm"):
            return None
        return None
    if isinstance(expr, ListExpr):
        return [eval_const_expr(item, ctx) for item in expr.items]
    if isinstance(expr, MapExpr):
        return {key: eval_const_expr(value, ctx) for key, value in expr.pairs.items()}
    if isinstance(expr, CallExpr):
        if expr.name == "new":
            return None
        return None
    return None


def interpolate_to_shell(expr: StrExpr, ctx: TranslateCtx, for_echo: bool, in_double_quote: bool) -> str:
    """Turn a Groovy string into shell script text.

    Single-quoted strings are literal (after Groovy escapes). Double-quoted
    strings resolve Groovy interpolation into shell variable references.
    """
    kind, raw = expr.kind, expr.raw
    interpolated = kind in ("d", "td")
    out: list[str] = []
    i = 0
    n = len(raw)
    while i < n:
        c = raw[i]
        if c == "\\" and i + 1 < n:
            nxt = raw[i + 1]
            literal_string = kind in ("s", "ts")
            if nxt == "$":
                out.append("\\$" if (literal_string or (for_echo and in_double_quote)) else "$")
            elif nxt == "n":
                out.append("\n")
            elif nxt == "t":
                out.append("\t")
            elif nxt == "r":
                out.append("\r")
            elif nxt == '"':
                out.append('\\"' if literal_string else '"')
            elif nxt in ("\\", "'"):
                out.append(nxt)
            else:
                out.append("\\" + nxt)
            i += 2
            continue
        if interpolated and c == "$":
            if i + 1 < n and raw[i + 1] == "{":
                depth = 1
                j = i + 2
                while j < n and depth > 0:
                    if raw[j] == "{":
                        depth += 1
                    elif raw[j] == "}":
                        depth -= 1
                    j += 1
                inner = raw[i + 2 : j - 1].strip()
                out.append(resolve_interpolation(inner, ctx, for_echo, in_double_quote))
                i = j
                continue
            m = re.match(r"\$([A-Za-z_][A-Za-z0-9_]*)", raw[i:])
            if m:
                out.append(resolve_interpolation(m.group(1), ctx, for_echo, in_double_quote))
                i += len(m.group(0))
                continue
        out.append(c)
        i += 1
    return "".join(out)


def resolve_interpolation(inner: str, ctx: TranslateCtx, for_echo: bool, in_double_quote: bool) -> str:
    inner = inner.strip()
    # local variables evaluated to constants
    if re.fullmatch(r"[A-Za-z_]\w*", inner):
        local = lookup_local(inner, ctx)
        if isinstance(local, str):
            return local
        if isinstance(local, bool):
            return "true" if local else "false"
        if isinstance(local, (int, float)):
            return str(local)
        if inner in ctx.env:
            return ctx.env[inner]
        return "${" + inner + "}"
    m = re.fullmatch(r"(?:env|params)\.([A-Za-z_]\w*)", inner)
    if m:
        if inner.startswith("env.") and m.group(1) in ctx.env:
            return ctx.env[m.group(1)]
        return "${" + m.group(1) + "}"
    # map access like HOST_SSH_PORTS[host] etc. -> shell variable fallback
    if re.fullmatch(r"[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*", inner):
        return "${" + inner.replace(".", "_") + "}"
    # fallback: leave a shell-like placeholder that is unlikely to break JSON
    return "${" + re.sub(r"[^A-Za-z0-9_]", "_", inner) + "}"


def shell_quote(text: str) -> str:
    return shlex.quote(text)


def render_expr_text(toks: list[Token]) -> str:
    """Render expression tokens into compact Groovy-like source text."""
    parts: list[str] = []
    prev: Token | None = None
    for tok in toks:
        if tok.kind == "nl":
            continue
        text = tok.text() if tok.kind == "str" else str(tok.value)
        if prev is None:
            parts.append(text)
        else:
            need_space = True
            if tok.kind == "op" and tok.value in (".", "?.", "(", ")", "[", "]", ","):
                need_space = False
            if prev.kind == "op" and prev.value in (".", "?.", "(", "[", "!", "!"):
                need_space = False
            if tok.kind == "op" and tok.value in (".", "?.", "(", "[") and prev.kind != "id":
                need_space = False
            if tok.kind == "op" and tok.value in (".", "?.", "(", "["):
                need_space = False
            if prev.kind == "op" and prev.value == ",":
                need_space = True
            if tok.kind == "op" and tok.value == ")":
                # no space before
                need_space = False
            if prev.kind == "op" and prev.value in ("(", "["):
                need_space = False
            if tok.kind == "op" and tok.value == "(" and prev.kind == "id":
                need_space = False
            if parts:
                parts.append(" " if need_space else "")
            parts.append(text)
        prev = tok
    return "".join(parts)


def tokens_to_condition(toks: list[Token], ctx: TranslateCtx) -> str:
    toks = [t for t in toks if t.kind != "nl"]
    # drop leading return
    if toks and toks[0].kind == "id" and toks[0].value == "return":
        toks = toks[1:]
    # Resolve loop/local constants so conditions do not depend on unknown runtime variables.
    resolved: list[Token] = []
    prev: Token | None = None
    for idx, tok in enumerate(toks):
        if tok.kind == "id" and not (prev and prev.kind == "op" and prev.value in (".", "?.")):
            following = toks[idx + 1] if idx + 1 < len(toks) else None
            if not (following and following.kind == "op" and following.value == "("):
                local = lookup_local(tok.value, ctx)
                if isinstance(local, str):
                    escaped = local.replace("\\", "\\\\").replace("'", "\\'")
                    tok = Token("str", ("s", escaped), tok.line)
                elif isinstance(local, bool):
                    tok = Token("id", "true" if local else "false", tok.line)
        resolved.append(tok)
        prev = tok
    toks = resolved
    text = render_expr_text(toks)
    text = text.strip()
    # sh(script: 'command -v xxx ...', returnStatus: true) == 0
    m = re.search(r"sh\s*\(\s*script:\s*['\"].*?command -v ([A-Za-z0-9_.-]+)", text)
    if m:
        present = shutil.which(m.group(1)) is not None
        return "'true'" if present else "'false'"
    # sh(returnStdout...) comparisons not supported except host OS checks.
    m = re.search(r"sh\s*\(\s*script\s*:\s*['\"]uname\s+-s['\"].*?\)\s*(?:\.trim\(\))?\s*==\s*['\"]([^'\"]+)['\"]", text)
    if m:
        return "'Linux' == '" + m.group(1) + "'"
    # safe navigation .trim()
    text = re.sub(r"\?\.\s*trim\s*\(\s*\)", "", text)
    text = text.replace("?.", ".")
    # membership: var in [a, b]
    def expand_in(match: re.Match[str]) -> str:
        var = match.group(1)
        items_text = match.group(2)
        items = split_top_text(items_text)
        if not items:
            return "false"
        return "(" + " || ".join(f"{var} == {item.strip()}" for item in items if item.strip()) + ")"

    text = re.sub(r"([A-Za-z_][\w.]*)\s+in\s+\[([^\]]*)\]", expand_in, text)
    # Groovy truthiness helpers
    text = re.sub(r"\s+as\s+Boolean\b", "", text)
    # strip trailing .trim() on plain string comparisons
    text = re.sub(r"\.trim\s*\(\s*\)", "", text)
    text = re.sub(r"\s+", " ", text).strip()
    return text


def split_top_text(text: str) -> list[str]:
    parts = []
    depth = 0
    cur = []
    quote = None
    i = 0
    while i < len(text):
        c = text[i]
        if quote:
            cur.append(c)
            if c == "\\" and i + 1 < len(text):
                cur.append(text[i + 1])
                i += 2
                continue
            if c == quote:
                quote = None
        elif c in "'\"":
            quote = c
            cur.append(c)
        elif c in "([{":
            depth += 1
            cur.append(c)
        elif c in ")]}":
            depth -= 1
            cur.append(c)
        elif c == "," and depth == 0:
            parts.append("".join(cur))
            cur = []
        else:
            cur.append(c)
        i += 1
    if cur:
        parts.append("".join(cur))
    return parts


def str_value(expr: Any, ctx: TranslateCtx) -> str | None:
    if isinstance(expr, StrExpr):
        if expr.kind in ("s", "ts"):
            return decode_escapes(expr.raw)
        return interpolate_to_shell(expr, ctx, for_echo=False, in_double_quote=False)
    if isinstance(expr, LiteralExpr) and isinstance(expr.value, str):
        return expr.value
    if isinstance(expr, IdentExpr):
        value = lookup_local(expr.name, ctx)
        if isinstance(value, str):
            return value
    return None


def plain_str(expr: Any) -> str | None:
    if isinstance(expr, StrExpr):
        if expr.kind in ("d", "td") and ("$" in expr.raw):
            return None
        return decode_escapes(expr.raw)
    if isinstance(expr, LiteralExpr) and isinstance(expr.value, str):
        return expr.value
    return None


def cred_ref(expr: Any, ctx: TranslateCtx) -> str:
    if isinstance(expr, StrExpr):
        value = plain_str(expr)
        if value is None:
            m = re.fullmatch(r"\$\{?([A-Za-z_]\w*)\}?", expr.raw.strip())
            if m:
                var = m.group(1)
                if var in ctx.env:
                    return ctx.env[var]
                local = lookup_local(var, ctx)
                if isinstance(local, str):
                    return local
                return var
            raise TranslationError(f"dynamic credential id is not supported: {expr}")
        return value
    if isinstance(expr, IdentExpr):
        name = expr.name
        if name.startswith("params."):
            return "param." + name[len("params.") :]
        if name.startswith("env."):
            var = name[len("env.") :]
            if var in ctx.env:
                return ctx.env[var]
            if var in ctx.constants and isinstance(ctx.constants[var], str):
                return ctx.constants[var]
            return "env." + var
        local = lookup_local(name, ctx)
        if isinstance(local, str):
            return local
        return name
    if isinstance(expr, LiteralExpr) and isinstance(expr.value, str):
        return expr.value
    if isinstance(expr, RawExpr):
        text = render_expr_text(expr.tokens)
        m = re.fullmatch(r"params\.([A-Za-z_]\w*)", text)
        if m:
            return "param." + m.group(1)
        m = re.fullmatch(r"env\.([A-Za-z_]\w*)", text)
        if m:
            var = m.group(1)
            if var in ctx.env:
                return ctx.env[var]
            return "env." + var
        m = re.fullmatch(r"['\"](.+?)['\"]", text)
        if m:
            return m.group(1)
        if re.fullmatch(r"[A-Za-z_]\w*", text):
            local = lookup_local(text, ctx)
            if isinstance(local, str):
                return local
            return text
    raise TranslationError(f"cannot resolve credential reference: {expr}")


def combined_when(ctx: TranslateCtx) -> str | None:
    parts = [p for p in ctx.when if p and p.strip()]
    if not parts:
        return None
    return " && ".join(parts)


def make_step(ctx: TranslateCtx, **fields: Any) -> dict[str, Any]:
    step = {k: v for k, v in fields.items() if v not in (None, "", [], {})}
    if ctx.dir:
        step["dir"] = ctx.dir
    if ctx.env:
        step["env"] = dict(ctx.env)
    if ctx.credentials:
        step["credentials"] = [dict(c) for c in ctx.credentials]
    if ctx.ssh_agent:
        step["ssh_agent"] = list(ctx.ssh_agent)
    when = combined_when(ctx)
    if when and fields.get("when") is None:
        step["when"] = when
    if ctx.timeout_secs and not step.get("timeout_secs"):
        step["timeout_secs"] = ctx.timeout_secs
    if ctx.retries and not step.get("retries"):
        step["retries"] = ctx.retries
    if ctx.dynamic_env and "sh" in step:
        prefix = "\n".join(ctx.dynamic_env)
        step["sh"] = prefix + "\n" + step["sh"]
    return step


def join_dir(base: str | None, child: str) -> str:
    child = child.strip().strip("/")
    if not child or child == ".":
        return base or ""
    if not base:
        return child
    return base.rstrip("/") + "/" + child


# ---------------------------------------------------------------------------
# Pipeline translation
# ---------------------------------------------------------------------------


@dataclass
class PipelineResult:
    job: dict[str, Any]
    notes: list[str]
    declarations: list[Any]


def parse_jenkinsfile(text: str) -> list[Any]:
    return Parser(lex(text)).parse_program()


def find_pipeline_call(program: list[Any]) -> Call:
    for stmt in program:
        if isinstance(stmt, Call) and stmt.name == "pipeline" and stmt.body is not None:
            return stmt
    raise TranslationError("no pipeline { ... } block found")


def translate_program(
    program: list[Any],
    job_name: str,
    remote: str | None,
    branch: str | None,
    git_credential: str | None,
) -> PipelineResult:
    ctx = TranslateCtx(job_name=job_name, remote=remote, branch=branch, git_credential=git_credential)
    for stmt in program:
        if isinstance(stmt, Def):
            value = eval_const_expr(stmt.value, ctx)
            ctx.constants[stmt.name] = value if value is not None else stmt.value
        elif isinstance(stmt, FuncDef):
            ctx.functions[stmt.name] = stmt
        elif isinstance(stmt, Assign):
            value = eval_const_expr(stmt.value, ctx)
            ctx.constants[stmt.target] = value if value is not None else stmt.value

    pipeline_call = find_pipeline_call(program)
    pipeline: dict[str, Any] = {"stages": []}
    parameters: list[dict[str, Any]] = []
    max_concurrent: int | None = None
    default_timeout: int | None = None
    env: dict[str, str] = {}
    credentials: dict[str, str] = {}
    post: dict[str, list[dict[str, Any]]] = {}
    notes: list[str] = []

    for stmt in pipeline_call.body or []:
        if not isinstance(stmt, Call):
            raise TranslationError(f"unsupported top-level pipeline statement: {stmt}")
        name = stmt.name
        if name == "agent":
            continue
        if name == "options":
            for opt in stmt.body or []:
                if isinstance(opt, Call):
                    if opt.name == "disableConcurrentBuilds":
                        max_concurrent = 1
                    elif opt.name == "timeout":
                        secs = timeout_seconds(opt.args)
                        if secs:
                            default_timeout = secs
                    # timestamps, ansiColor, buildDiscarder, skipDefaultCheckout ignored
            continue
        if name == "parameters":
            for param in stmt.body or []:
                if isinstance(param, Call):
                    parameters.append(translate_parameter(param))
            continue
        if name == "environment":
            for entry in stmt.body or []:
                if not isinstance(entry, Assign):
                    continue
                key = entry.target
                value = entry.value
                if isinstance(value, CallExpr) and value.name == "credentials":
                    cred = value.args.positional[0] if value.args.positional else None
                    if cred is not None:
                        credentials[key] = cred_ref(cred, ctx)
                    continue
                if isinstance(value, CallExpr) and value.name == "new":
                    continue
                if isinstance(value, RawExpr) and re.search(r"new\s+Date\s*\(\s*\)", render_expr_text(value.tokens)):
                    ctx.dynamic_env.append(f"export {key}=$(date +%Y%m%d%H%M%S)")
                    continue
                static = plain_str(value)
                if static is not None:
                    env[key] = static
                elif isinstance(value, StrExpr):
                    # dynamic value like "${params.X}" - parameters are already exported
                    raw = value.raw.strip()
                    m = re.fullmatch(r"\$\{(?:env|params)\.([A-Za-z_]\w*)\}", raw)
                    if m:
                        continue
                    exported = interpolate_to_shell(value, ctx, for_echo=False, in_double_quote=True)
                    escaped = (
                        exported.replace("\\", "\\\\")
                        .replace('"', '\\"')
                        .replace("`", "\\`")
                    )
                    ctx.dynamic_env.append(f'export {key}="{escaped}"')
                    notes.append(f"converted dynamic pipeline env {key} to shell export")
                else:
                    notes.append(f"skipped dynamic pipeline env {key}")
            continue
        if name == "triggers":
            continue
        if name == "stages":
            ctx.env.update(env)
            for stage_call in stmt.body or []:
                if isinstance(stage_call, Call) and stage_call.name == "stage":
                    pipeline["stages"].extend(translate_stage(stage_call, ctx, default_timeout))
                elif isinstance(stage_call, Call):
                    pipeline["stages"].extend(translate_stage(stage_call, ctx, default_timeout))
            continue
        if name == "post":
            translate_post(stmt, ctx, post)
            continue
        notes.append(f"ignored pipeline block '{name}'")

    if credentials:
        pipeline["credentials"] = credentials
    if env:
        pipeline["env"] = env
    if default_timeout:
        ctx.timeout_secs = default_timeout
    if not ctx.shared.get("checkout_seen") and remote:
        checkout = make_step(ctx, git={"url": remote, **({"branch": branch} if branch else {}), **({"credentials": git_credential} if git_credential else {})}, name="Checkout")
        pipeline["stages"].insert(0, {"name": "Checkout", "steps": [checkout]})
        notes.append("added default Checkout stage (Jenkins default checkout)")
    if ctx.artifacts:
        pipeline["artifacts"] = dedupe(ctx.artifacts)
    if post:
        pipeline["post"] = {k: v for k, v in post.items() if v}
    if not pipeline["stages"]:
        raise TranslationError("pipeline has no stages")
    job = {
        "name": job_name,
        "pipeline": pipeline,
        "parameters": parameters,
    }
    if max_concurrent:
        job["max_concurrent"] = max_concurrent
    return PipelineResult(job, notes, program)


def translator_ctx_with_pipeline_env(ctx: TranslateCtx, env: dict[str, str], credentials: dict[str, str]) -> TranslateCtx:
    c = ctx.copy()
    c.env.update(env)
    for key, cid in credentials.items():
        # Pipeline-level credentials are resolved by the controller into env,
        # not step bindings. Keep them out of step credential lists.
        pass
    return c


def translate_parameter(call: Call) -> dict[str, Any]:
    name_expr = call.args.named.get("name") or (call.args.positional[0] if call.args.positional else None)
    name = plain_str(name_expr)
    if not name:
        raise TranslationError(f"parameter without a name: {call}")
    default_expr = call.args.named.get("defaultValue")
    if default_expr is None and len(call.args.positional) > 1:
        default_expr = call.args.positional[1]
    desc_expr = call.args.named.get("description")
    if desc_expr is None and len(call.args.positional) > 2:
        desc_expr = call.args.positional[2]
    default: str | None = None
    if isinstance(default_expr, LiteralExpr) and isinstance(default_expr.value, bool):
        default = "true" if default_expr.value else "false"
    elif default_expr is not None:
        default = plain_str(default_expr)
        if default is None and isinstance(default_expr, IdentExpr):
            default = default_expr.name
    param = {"name": name, "required": False}
    if default is not None:
        param["default"] = default
    desc = plain_str(desc_expr) if desc_expr is not None else None
    if desc:
        param["description"] = desc
    return param


def timeout_seconds(args: Args) -> int | None:
    time_expr = args.named.get("time") or (args.positional[0] if args.positional else None)
    unit_expr = args.named.get("unit")
    time_val = None
    if isinstance(time_expr, LiteralExpr):
        time_val = float(time_expr.value)
    elif isinstance(time_expr, StrExpr):
        try:
            time_val = float(decode_escapes(time_expr.raw))
        except ValueError:
            time_val = None
    if time_val is None:
        return None
    unit = plain_str(unit_expr) if unit_expr is not None else "MINUTES"
    mult = {"SECONDS": 1, "MINUTES": 60, "HOURS": 3600}.get((unit or "MINUTES").upper(), 60)
    return max(1, int(time_val * mult))


def translate_when(call: Call, ctx: TranslateCtx) -> str:
    body = call.body or []
    parts: list[str] = []
    for stmt in body:
        if not isinstance(stmt, Call):
            continue
        if stmt.name == "branch":
            arg = stmt.args.positional[0] if stmt.args.positional else stmt.args.named.get("pattern")
            branch = plain_str(arg)
            if branch is None:
                raise TranslationError(f"unsupported branch condition: {stmt}")
            parts.append(f"branch == '{branch}'")
        elif stmt.name == "expression":
            inner = stmt.body or []
            toks: list[Token] = []
            for inner_stmt in inner:
                if isinstance(inner_stmt, Return):
                    toks.extend(inner_stmt.value_tokens)
                elif isinstance(inner_stmt, RawStmt):
                    toks.extend(inner_stmt.tokens)
                else:
                    raise TranslationError(f"unsupported expression statement in when: {inner_stmt}")
            if toks:
                parts.append(tokens_to_condition(toks, ctx))
        elif stmt.name in ("anyOf", "allOf"):
            sub = [translate_when(Call("when", Args(), stmt.body, stmt.line), ctx) for _ in [0]]
            # parse each child call directly
            child_parts = []
            for child in stmt.body or []:
                if isinstance(child, Call):
                    child_parts.append(translate_when(Call("when", Args(), [child], stmt.line), ctx))
            joiner = " || " if stmt.name == "anyOf" else " && "
            if child_parts:
                parts.append("(" + joiner.join(child_parts) + ")")
        elif stmt.name == "not":
            inner = translate_when(Call("when", Args(), stmt.body, stmt.line), ctx)
            parts.append(f"!({inner})")
        elif stmt.name == "equals":
            expected = plain_str(stmt.args.named.get("expected"))
            actual_expr = stmt.args.named.get("actual")
            if isinstance(actual_expr, RawExpr):
                actual = render_expr_text(actual_expr.tokens)
            else:
                actual = plain_str(actual_expr) or ""
            if expected is not None:
                parts.append(f"{actual} == '{expected}'")
        elif stmt.name == "beforeAgent":
            continue
        else:
            raise TranslationError(f"unsupported when condition '{stmt.name}'")
    if not parts:
        return ""
    return " && ".join(parts)


def translate_stage(call: Call, base_ctx: TranslateCtx, default_timeout: int | None) -> list[dict[str, Any]]:
    name_expr = call.args.positional[0] if call.args.positional else None
    stage_name = plain_str(name_expr)
    if stage_name is None:
        raise TranslationError(f"stage without a name at line {call.line}")
    ctx = base_ctx.copy()
    if default_timeout and ctx.timeout_secs is None:
        ctx.timeout_secs = default_timeout
    stages: list[dict[str, Any]] = []
    stage: dict[str, Any] = {"name": stage_name}
    parallel_children: list[dict[str, Any]] = []
    matrix: dict[str, Any] | None = None
    nested_stages_calls: list[Call] = []
    steps_out: list[dict[str, Any]] = []
    post_calls: list[Call] = []
    stage_when: str | None = None
    body = call.body or []
    # first pass: environment and when (order independent in Jenkins)
    for stmt in body:
        if not isinstance(stmt, Call):
            continue
        if stmt.name == "when":
            cond = translate_when(stmt, ctx)
            if cond:
                stage_when = cond
                ctx.when.append(cond)
        elif stmt.name == "environment":
            apply_environment_block(stmt, ctx)
        elif stmt.name == "agent":
            label = stmt.args.named.get("label")
            if label is None and stmt.body:
                for s in stmt.body:
                    if isinstance(s, Call) and s.name == "label":
                        label = s.args.positional[0] if s.args.positional else None
            if label is not None:
                ctx.notes.append(f"stage '{stage_name}' agent label ignored: {plain_str(label)}")
    # second pass
    for stmt in body:
        if not isinstance(stmt, Call):
            continue
        if stmt.name in ("when", "environment", "agent", "options", "post"):
            if stmt.name == "post":
                post_calls.append(stmt)
            continue
        if stmt.name == "steps":
            translate_statements(stmt.body or [], ctx, steps_out)
        elif stmt.name == "parallel":
            for child in stmt.body or []:
                if isinstance(child, Call) and child.name == "stage":
                    parallel_children.extend(translate_stage(child, ctx, default_timeout))
                elif isinstance(child, Call):
                    parallel_children.extend(translate_stage(child, ctx, default_timeout))
        elif stmt.name == "stages":
            nested_stages_calls.append(stmt)
        elif stmt.name == "matrix":
            matrix = translate_matrix(stmt, ctx, default_timeout)
        else:
            raise TranslationError(f"line {stmt.line}: unsupported stage block '{stmt.name}' in stage '{stage_name}'")
    # stage post: collect artifacts, ignore junit/mail/cleanWs
    for post in post_calls:
        for section in post.body or []:
            if isinstance(section, Call) and section.body:
                tmp: list[dict[str, Any]] = []
                translate_statements(section.body, ctx, tmp)
                # Only archiveArtifacts side effects are kept; runtime steps like junit are skipped.
    if nested_stages_calls:
        # Flatten nested sequential stages, carrying this stage's condition/environment.
        flattened: list[dict[str, Any]] = []
        for nested in nested_stages_calls:
            for child in nested.body or []:
                if isinstance(child, Call) and child.name == "stage":
                    flattened.extend(translate_stage(child, ctx, default_timeout))
        for child in flattened:
            if stage_when:
                existing = child.get("when")
                child["when"] = f"({stage_when}) && ({existing})" if existing else stage_when
        return flattened
    if steps_out:
        stage["steps"] = steps_out
    if parallel_children:
        stage["parallel"] = parallel_children
    if matrix is not None:
        stage["matrix"] = matrix
    if stage_when:
        stage["when"] = stage_when
    stages.append(stage)
    return stages


def apply_environment_block(call: Call, ctx: TranslateCtx) -> None:
    for entry in call.body or []:
        if not isinstance(entry, Assign):
            continue
        key = entry.target
        value = entry.value
        if isinstance(value, CallExpr) and value.name == "credentials":
            cred = value.args.positional[0] if value.args.positional else None
            if cred is None:
                continue
            cid = cred_ref(cred, ctx)
            stage_credential_binding(cid, key, ctx)
            continue
        static = plain_str(value)
        if static is not None:
            ctx.env[key] = static
        elif isinstance(value, CallExpr) and value.name == "new":
            continue
        elif isinstance(value, StrExpr):
            # dynamic env like "${params.USE_SUPABASE}" is already exported as params
            raw = value.raw.strip()
            if re.fullmatch(r"\$\{(?:env|params)\.([A-Za-z_]\w*)\}", raw):
                var = re.search(r"\$\{(?:env|params)\.([A-Za-z_]\w*)\}", raw).group(1)
                ctx.dynamic_env.append(f'export {key}="${{{var}}}"')
            else:
                ctx.notes.append(f"skipped dynamic env {key}")


def stage_credential_binding(cid: str, key: str, ctx: TranslateCtx) -> None:
    binding = {"id": cid, "env": key}
    if binding not in ctx.credentials:
        ctx.credentials.append(binding)


def translate_matrix(call: Call, ctx: TranslateCtx, default_timeout: int | None) -> dict[str, Any]:
    axes: list[dict[str, Any]] = []
    stages: list[dict[str, Any]] = []
    post: dict[str, list[dict[str, Any]]] = {}
    for stmt in call.body or []:
        if not isinstance(stmt, Call):
            continue
        if stmt.name == "axes":
            for axis_call in stmt.body or []:
                if not isinstance(axis_call, Call) or axis_call.name != "axis":
                    continue
                axis_name = None
                values: list[str] = []
                for item in axis_call.body or []:
                    if not isinstance(item, Call):
                        continue
                    if item.name == "name":
                        arg = item.args.positional[0] if item.args.positional else None
                        axis_name = plain_str(arg)
                    elif item.name == "values":
                        for arg in item.args.positional:
                            val = plain_str(arg)
                            if val is not None:
                                values.append(val)
                if not axis_name or not values:
                    raise TranslationError("matrix axis without name or values")
                axes.append({"name": axis_name, "values": values})
        elif stmt.name == "stages":
            for child in stmt.body or []:
                if isinstance(child, Call) and child.name == "stage":
                    stages.extend(translate_stage(child, ctx, default_timeout))
        elif stmt.name == "post":
            translate_post(stmt, ctx, post)
        elif stmt.name == "when":
            ctx.notes.append("ignored matrix when")
    matrix: dict[str, Any] = {"axes": axes, "stages": stages}
    if post:
        matrix["post"] = {k: v for k, v in post.items() if v}
    return matrix


def translate_post(call: Call, ctx: TranslateCtx, post: dict[str, list[dict[str, Any]]]) -> None:
    for section in call.body or []:
        if not isinstance(section, Call):
            continue
        key = section.name
        if key not in ("success", "failure", "always"):
            continue
        steps: list[dict[str, Any]] = []
        translate_statements(section.body or [], ctx, steps)
        if steps:
            post.setdefault(key, []).extend(steps)


def translate_statements(stmts: list[Any], ctx: TranslateCtx, out: list[dict[str, Any]]) -> None:
    for stmt in stmts:
        if isinstance(stmt, Call):
            translate_call(stmt, ctx, out)
        elif isinstance(stmt, If):
            cond = tokens_to_condition(stmt.cond_tokens, ctx)
            then_ctx = ctx.copy()
            then_ctx.when.append(cond)
            translate_statements(stmt.then_body, then_ctx, out)
            if stmt.else_body:
                else_ctx = ctx.copy()
                else_ctx.when.append(f"!({cond})")
                translate_statements(stmt.else_body, else_ctx, out)
        elif isinstance(stmt, For):
            iterable = evaluate_iterable(stmt.iter_tokens, ctx)
            for item in iterable:
                loop_ctx = ctx.copy()
                loop_ctx.locals[stmt.var] = item
                translate_statements(stmt.body, loop_ctx, out)
        elif isinstance(stmt, Def):
            value = eval_const_expr(stmt.value, ctx)
            if value is None and isinstance(stmt.value, RawExpr):
                raw_text = render_expr_text(stmt.value.tokens).strip()
                if raw_text.startswith("{"):
                    # closure/groovy helper definition; skipped
                    continue
                if re.search(r"new\s+Date\s*\(\s*\)\s*\.\s*format", raw_text):
                    ctx.locals[stmt.name] = "${" + stmt.name + "}"
                    ctx.dynamic_env.append(f"export {stmt.name}=$(date +%Y%m%d%H%M%S)")
                    continue
                if re.fullmatch(r"\[\s*\]\s+as\s+\w+", raw_text):
                    ctx.locals[stmt.name] = []
                    continue
                if re.fullmatch(r"\[\s*:\s*\]", raw_text):
                    ctx.locals[stmt.name] = {}
                    continue
                value = evaluate_index_expr(stmt.value.tokens, ctx)
            if value is not None:
                ctx.locals[stmt.name] = value
            elif isinstance(stmt.value, RawExpr):
                raw_text = render_expr_text(stmt.value.tokens).strip()
                if raw_text.startswith("{"):
                    continue
                raise TranslationError(f"line {stmt.line}: unsupported def {stmt.name} = {raw_text[:120]}")
            else:
                raise TranslationError(f"line {stmt.line}: unsupported def {stmt.name}")
        elif isinstance(stmt, Assign):
            apply_assignment(stmt, ctx, out)
        elif isinstance(stmt, Try):
            translate_statements(stmt.body, ctx, out)
        elif isinstance(stmt, Return):
            pass
        elif isinstance(stmt, FuncDef):
            ctx.functions[stmt.name] = stmt
        elif isinstance(stmt, RawStmt):
            text = render_expr_text(stmt.tokens).strip()
            if not text:
                continue
            # list mutation: hosts.add('pinky')
            m = re.fullmatch(r"([A-Za-z_]\w*)\.add\s*\(\s*(['\"])(.*?)\2\s*\)", text)
            if m:
                base = lookup_local(m.group(1), ctx)
                if isinstance(base, list):
                    base = list(base)
                    base.append(m.group(3))
                    ctx.locals[m.group(1)] = base
                    continue
            raise TranslationError(f"line {stmt.line}: unsupported statement: {text[:120]}")
        else:
            raise TranslationError(f"unsupported script statement: {stmt}")


def evaluate_iterable(tokens: list[Token], ctx: TranslateCtx) -> list[Any]:
    text = render_expr_text(tokens).strip()
    value = evaluate_index_expr(tokens, ctx)
    if isinstance(value, list):
        return value
    if isinstance(value, dict):
        return list(value.keys())
    raise TranslationError(f"unsupported for-loop iterable: {text}")


def strip_outer_parens(text: str) -> str:
    text = text.strip()
    while text.startswith("(") and text.endswith(")"):
        depth = 0
        ok = True
        in_str = None
        for i, c in enumerate(text):
            if in_str:
                if c == in_str and text[i - 1] != "\\":
                    in_str = None
            elif c in "'\"":
                in_str = c
            elif c == "(":
                depth += 1
            elif c == ")":
                depth -= 1
                if depth == 0 and i != len(text) - 1:
                    ok = False
                    break
        if not ok or depth != 0:
            break
        text = text[1:-1].strip()
    return text


def evaluate_index_expr(tokens: list[Token], ctx: TranslateCtx) -> Any:
    text = strip_outer_parens(render_expr_text(tokens).strip())
    # ternary: host in ['a','b'] ? 'x' : 'y'
    m = re.fullmatch(r"([A-Za-z_]\w*)\s+in\s*\[([^\]]*)\]\s*\?\s*['\"]([^'\"]*)['\"]\s*:\s*['\"]([^'\"]*)['\"]", text)
    if m:
        value = lookup_local(m.group(1), ctx)
        items = [s.strip().strip("'\"") for s in split_top_text(m.group(2))]
        return m.group(3) if value in items else m.group(4)
    # optional default: NAME[key] ?: []
    m = re.fullmatch(r"([A-Za-z_]\w*)\s*\[\s*([^\]]+?)\s*\]\s*\?:\s*\[\s*\]", text)
    if m:
        base = lookup_local(m.group(1), ctx)
        key_raw = m.group(2).strip()
        key = decode_escapes(key_raw[1:-1]) if key_raw[:1] in "'\"" and key_raw[-1:] == key_raw[:1] else lookup_local(key_raw, ctx)
        if isinstance(base, dict):
            return base.get(key, [])
        return []
    # optional default: NAME[key] ?: 'default'
    m = re.fullmatch(r"([A-Za-z_]\w*)\s*\[\s*([^\]]+?)\s*\]\s*\?:\s*['\"]([^'\"]*)['\"]", text)
    if m:
        base = lookup_local(m.group(1), ctx)
        key_raw = m.group(2).strip()
        key = decode_escapes(key_raw[1:-1]) if key_raw[:1] in "'\"" and key_raw[-1:] == key_raw[:1] else lookup_local(key_raw, ctx)
        if isinstance(base, dict):
            return base.get(key, m.group(3))
        return m.group(3)
    # map lookup: NAME['key'] or NAME[key]
    m = re.fullmatch(r"([A-Za-z_]\w*)\s*\[\s*([^\]]+?)\s*\]", text)
    if m:
        base = lookup_local(m.group(1), ctx)
        key_raw = m.group(2).strip()
        key = decode_escapes(key_raw[1:-1]) if key_raw[:1] in "'\"" and key_raw[-1:] == key_raw[:1] else lookup_local(key_raw, ctx)
        if isinstance(base, dict):
            return base.get(key)
        return None
    m = re.fullmatch(r"([A-Za-z_]\w*)\.get\s*\(\s*([^,]+?)\s*,\s*['\"]([^'\"]*)['\"]\s*\)", text)
    if m:
        base = lookup_local(m.group(1), ctx)
        key_raw = m.group(2).strip()
        key = decode_escapes(key_raw[1:-1]) if key_raw[:1] in "'\"" and key_raw[-1:] == key_raw[:1] else lookup_local(key_raw, ctx)
        if isinstance(base, dict):
            return base.get(key, m.group(3))
        return m.group(3)
    m = re.fullmatch(r"([A-Za-z_]\w*)\.get\s*\(\s*([^,]+?)\s*,\s*([A-Za-z_]\w*)\s*\)", text)
    if m:
        base = lookup_local(m.group(1), ctx)
        key_raw = m.group(2).strip()
        key = decode_escapes(key_raw[1:-1]) if key_raw[:1] in "'\"" and key_raw[-1:] == key_raw[:1] else lookup_local(key_raw, ctx)
        default = lookup_local(m.group(3), ctx)
        if default is None:
            default = m.group(3)
        if isinstance(base, dict):
            return base.get(key, default)
        return default
    m = re.fullmatch(r"([A-Za-z_]\w*)", text)
    if m:
        return lookup_local(m.group(1), ctx)
    if text.startswith("[") and text.endswith("]"):
        inner = tokens[1:-1] if tokens and tokens[0].value == "[" else []
        expr = expr_from_tokens(inner)
        return eval_const_expr(expr, ctx)
    return None


def apply_assignment(stmt: Assign, ctx: TranslateCtx, out: list[dict[str, Any]]) -> None:
    target = stmt.target
    # map/list index assignment like ENV_FILES['pinky'] = 'id'
    m = re.fullmatch(r"([A-Za-z_]\w*)\s*\[\s*['\"]([^'\"]+)['\"]\s*\]", target)
    if m:
        base = lookup_local(m.group(1), ctx)
        value = eval_const_expr(stmt.value, ctx)
        if isinstance(base, dict) and value is not None:
            base = dict(base)
            base[m.group(2)] = value
            ctx.locals[m.group(1)] = base
            return
        raise TranslationError(f"line {stmt.line}: unsupported map assignment {target}")
    if target.startswith("env."):
        key = target[4:]
        value = stmt.value
        static = plain_str(value)
        if static is not None:
            ctx.env[key] = static
            return
        if isinstance(value, StrExpr):
            converted = interpolate_to_shell(value, ctx, for_echo=False, in_double_quote=True)
            ctx.dynamic_env.append(f'export {key}="{converted}"')
            return
        if isinstance(value, LiteralExpr):
            ctx.env[key] = "true" if value.value is True else "false" if value.value is False else str(value.value)
            return
        if isinstance(value, RawExpr):
            text = render_expr_text(value.tokens).strip()
            m = re.fullmatch(r"params\.([A-Za-z_]\w*)", text)
            if m:
                ctx.dynamic_env.append(f'export {key}="${{{m.group(1)}}}"')
                return
            m = re.fullmatch(r"env\.([A-Za-z_]\w*)", text)
            if m:
                ctx.dynamic_env.append(f'export {key}="${{{m.group(1)}}}"')
                return
        raise TranslationError(f"line {stmt.line}: unsupported env assignment {target}")
    if "." not in target and "[" not in target:
        value = eval_const_expr(stmt.value, ctx)
        if value is not None:
            ctx.locals[target] = value
            return
        value = evaluate_index_expr(stmt.value.tokens, ctx) if isinstance(stmt.value, RawExpr) else None
        if value is not None:
            ctx.locals[target] = value
            return
        # assignments to closure/helper variables ignored when not used as steps
        ctx.locals[target] = stmt.value
        return
    raise TranslationError(f"line {stmt.line}: unsupported assignment to {target}")


def translate_call(call: Call, ctx: TranslateCtx, out: list[dict[str, Any]]) -> None:
    name = call.name
    if name in ("script", "node", "withContext"):
        translate_statements(call.body or [], ctx, out)
        return
    if name == "sh":
        handle_sh(call, ctx, out)
        return
    if name == "echo":
        handle_echo(call, ctx, out)
        return
    if name == "checkout":
        handle_checkout(call, ctx, out)
        return
    if name == "git":
        handle_git(call, ctx, out)
        return
    if name == "dir":
        sub = plain_str(call.args.positional[0]) if call.args.positional else None
        if sub is None:
            raise TranslationError(f"line {call.line}: dir requires a literal path")
        inner_ctx = ctx.copy()
        inner_ctx.dir = join_dir(ctx.dir, sub)
        translate_statements(call.body or [], inner_ctx, out)
        return
    if name == "withCredentials":
        inner_ctx = ctx.copy()
        bindings = parse_credentials(call.args, ctx)
        for binding in bindings:
            if binding not in inner_ctx.credentials:
                inner_ctx.credentials.append(binding)
        translate_statements(call.body or [], inner_ctx, out)
        return
    if name == "sshagent":
        inner_ctx = ctx.copy()
        creds = call.args.named.get("credentials")
        if creds is None and call.args.positional:
            creds = call.args.positional[0]
        if isinstance(creds, ListExpr):
            for item in creds.items:
                ref = cred_ref(item, ctx)
                if ref not in inner_ctx.ssh_agent:
                    inner_ctx.ssh_agent.append(ref)
        elif isinstance(creds, IdentExpr):
            ref = cred_ref(creds, ctx)
            if ref not in inner_ctx.ssh_agent:
                inner_ctx.ssh_agent.append(ref)
        else:
            raise TranslationError(f"line {call.line}: unsupported sshagent credentials")
        translate_statements(call.body or [], inner_ctx, out)
        return
    if name == "withEnv":
        inner_ctx = ctx.copy()
        env_list = call.args.positional[0] if call.args.positional else None
        if not isinstance(env_list, ListExpr):
            raise TranslationError(f"line {call.line}: withEnv expects a list")
        for item in env_list.items:
            text = plain_str(item)
            if text is None or "=" not in text:
                raise TranslationError(f"line {call.line}: unsupported withEnv entry")
            key, value = text.split("=", 1)
            if "$" in value:
                # convert env.X / params.X inside the value into shell expansion
                converted = re.sub(r"\$\{(?:env|params)\.([A-Za-z_]\w*)\}", r"${\1}", value)
                converted = re.sub(r"\$([A-Za-z_]\w*)", r"${\1}", converted)
                inner_ctx.dynamic_env.append(f'export {key}="{converted}"')
            else:
                inner_ctx.env[key] = value
        translate_statements(call.body or [], inner_ctx, out)
        return
    if name == "timeout":
        inner_ctx = ctx.copy()
        secs = timeout_seconds(call.args)
        if secs:
            inner_ctx.timeout_secs = secs
        translate_statements(call.body or [], inner_ctx, out)
        return
    if name == "retry":
        inner_ctx = ctx.copy()
        count_expr = call.args.positional[0] if call.args.positional else None
        count = int(count_expr.value) if isinstance(count_expr, LiteralExpr) else 1
        inner_ctx.retries = max(inner_ctx.retries, max(0, count - 1))
        translate_statements(call.body or [], inner_ctx, out)
        return
    if name in ("stash", "unstash"):
        return
    if name == "archiveArtifacts":
        handle_archive(call, ctx)
        return
    if name in ("junit", "mail", "cleanWs", "deleteDir", "install"):
        return
    if name == "input":
        message = plain_str(call.args.named.get("message")) or "Approval requested"
        ctx.notes.append(f"input step converted to log message: {message}")
        out.append(make_step(ctx, sh=f"echo {shell_quote('Approval step (auto-continued): ' + message)}"))
        return
    if name == "error":
        message_expr = call.args.positional[0] if call.args.positional else call.args.named.get("message")
        msg = str_value(message_expr, ctx) if message_expr is not None else "Pipeline error"
        out.append(make_step(ctx, sh=f"printf '%s\\n' {shell_quote(msg)} >&2; exit 1"))
        return
    if name == "sleep":
        secs = 0
        if call.args.positional and isinstance(call.args.positional[0], LiteralExpr):
            secs = int(float(call.args.positional[0].value))
        elif "time" in call.args.named and isinstance(call.args.named["time"], LiteralExpr):
            secs = int(float(call.args.named["time"].value))
        unit = plain_str(call.args.named.get("unit")) if "unit" in call.args.named else "SECONDS"
        if unit == "MINUTES":
            secs *= 60
        out.append(make_step(ctx, sh=f"sleep {max(0, secs)}"))
        return
    if name == "writeFile":
        handle_write_file(call, ctx, out)
        return
    if name == "parallel":
        # Map-style parallel branches run sequentially in Rustkins; each branch keeps its steps.
        if call.args.named:
            ctx.notes.append(f"line {call.line}: map-style parallel branches run sequentially")
            for key, value in call.args.named.items():
                if isinstance(value, RawExpr) and value.tokens and value.tokens[0].value == "{":
                    translate_statements(statements_from_brace_tokens(value.tokens), ctx, out)
                else:
                    raise TranslationError(f"line {call.line}: unsupported parallel branch '{key}'")
            return
        raise TranslationError(f"line {call.line}: unsupported parallel syntax")
    if name in ("catchError", "warnError"):
        inner_ctx = ctx.copy()
        translate_statements(call.body or [], inner_ctx, out)
        return
    # user-defined helper function: bind parameters and translate the body inline
    if name in ctx.functions and len(ctx.shared.get("call_depth", [])) < 4:
        func = ctx.functions[name]
        inner_ctx = ctx.copy()
        for idx, param in enumerate(func.params):
            if idx < len(call.args.positional):
                arg = call.args.positional[idx]
            elif param in call.args.named:
                arg = call.args.named[param]
            else:
                arg = None
            value = None
            if arg is not None:
                value = eval_const_expr(arg, inner_ctx)
                if value is None and isinstance(arg, RawExpr):
                    value = evaluate_index_expr(arg.tokens, inner_ctx)
                if value is None and isinstance(arg, (IdentExpr, RawExpr)):
                    if isinstance(arg, IdentExpr):
                        arg_name = arg.name
                    else:
                        arg_text = render_expr_text(arg.tokens).strip()
                        arg_name = arg_text if re.fullmatch(r"[A-Za-z_]\w*", arg_text) else None
                    if arg_name is not None:
                        if arg_name in inner_ctx.env:
                            value = inner_ctx.env[arg_name]
                        elif lookup_local(arg_name, inner_ctx) is not None:
                            value = lookup_local(arg_name, inner_ctx)
                        elif any(re.match(rf"export {re.escape(arg_name)}=", item) for item in inner_ctx.dynamic_env):
                            value = "${" + arg_name + "}"
                        else:
                            value = plain_str(arg) or arg_name
                if value is None:
                    value = str_value(arg, inner_ctx)
            inner_ctx.locals[param] = value
        depth = ctx.shared.setdefault("call_depth", [])
        depth.append(name)
        try:
            translate_statements(func.body, inner_ctx, out)
        finally:
            depth.pop()
        return
    if name in ctx.functions:
        raise TranslationError(f"line {call.line}: call to helper function '{name}' needs a job-specific translation")
    # unknown closure-less DSL call inside script: ignore log-only helpers? fail loudly
    if call.body is not None:
        raise TranslationError(f"line {call.line}: unsupported closure call '{name}'")
    raise TranslationError(f"line {call.line}: unsupported call '{name}'")


def handle_sh(call: Call, ctx: TranslateCtx, out: list[dict[str, Any]]) -> None:
    script_expr = call.args.named.get("script")
    if script_expr is None and call.args.positional:
        script_expr = call.args.positional[0]
    if script_expr is None:
        raise TranslationError(f"line {call.line}: sh without a script")
    if isinstance(script_expr, RawExpr):
        # maybe a variable holding a string
        text = render_expr_text(script_expr.tokens)
        local = lookup_local(text.strip(), ctx)
        if isinstance(local, str):
            script = local
        else:
            raise TranslationError(f"line {call.line}: unsupported sh script expression: {text[:100]}")
    elif isinstance(script_expr, IdentExpr):
        local = lookup_local(script_expr.name, ctx)
        if isinstance(local, str):
            script = local
        else:
            raise TranslationError(f"line {call.line}: unknown sh script variable {script_expr.name}")
    elif isinstance(script_expr, StrExpr):
        script = interpolate_to_shell(script_expr, ctx, for_echo=False, in_double_quote=False)
    else:
        raise TranslationError(f"line {call.line}: unsupported sh script argument")
    if call.args.named.get("returnStdout") or call.args.named.get("returnStatus"):
        raise TranslationError(f"line {call.line}: sh with returnStdout/returnStatus needs job-specific translation")
    label_expr = call.args.named.get("label")
    label = plain_str(label_expr) if label_expr is not None else None
    fields: dict[str, Any] = {"sh": script}
    if label:
        fields["name"] = label
    out.append(make_step(ctx, **fields))


def handle_echo(call: Call, ctx: TranslateCtx, out: list[dict[str, Any]]) -> None:
    expr = call.args.positional[0] if call.args.positional else call.args.named.get("message")
    if isinstance(expr, StrExpr) and expr.kind in ("s", "ts"):
        text = decode_escapes(expr.raw)
        script = f"printf '%s\\n' {shell_quote(text)}"
    elif isinstance(expr, StrExpr):
        text = interpolate_to_shell(expr, ctx, for_echo=True, in_double_quote=True)
        escaped = text.replace("\\", "\\\\").replace('"', '\\"').replace("`", "\\`")
        # undo escaping for legitimate shell variable expansions: we built \${? no, only \$ escapes from raw
        script = f'printf \'%s\\n\' "{escaped}"'
    else:
        value = str_value(expr, ctx)
        text = value if value is not None else ""
        script = f"printf '%s\\n' {shell_quote(text)}"
    out.append(make_step(ctx, sh=script))


def handle_checkout(call: Call, ctx: TranslateCtx, out: list[dict[str, Any]]) -> None:
    if ctx.shared.get("checkout_seen"):
        return
    if not ctx.remote:
        raise TranslationError(f"line {call.line}: checkout scm but no repository URL is known")
    ctx.shared["checkout_seen"] = True
    git: dict[str, Any] = {"url": ctx.remote}
    if ctx.branch:
        git["branch"] = ctx.branch
    if ctx.git_credential:
        git["credentials"] = ctx.git_credential
    out.append(make_step(ctx, git=git, name="Checkout"))


def handle_git(call: Call, ctx: TranslateCtx, out: list[dict[str, Any]]) -> None:
    url = plain_str(call.args.named.get("url")) if "url" in call.args.named else (
        plain_str(call.args.positional[0]) if call.args.positional else None
    )
    if not url:
        raise TranslationError(f"line {call.line}: git step without url")
    branch = plain_str(call.args.named.get("branch")) if "branch" in call.args.named else None
    cred = call.args.named.get("credentialsId")
    git: dict[str, Any] = {"url": url}
    if branch:
        git["branch"] = branch
    if cred is not None:
        git["credentials"] = cred_ref(cred, ctx)
    out.append(make_step(ctx, git=git))


def parse_credentials(args: Args, ctx: TranslateCtx) -> list[dict[str, Any]]:
    cred_expr = args.positional[0] if args.positional else args.named.get("bindings")
    if isinstance(cred_expr, ListExpr):
        items = cred_expr.items
    elif isinstance(cred_expr, IdentExpr):
        local = lookup_local(cred_expr.name, ctx)
        if isinstance(local, list):
            return []
        raise TranslationError(f"unsupported dynamic credentials list {cred_expr.name}")
    else:
        raise TranslationError(f"unsupported withCredentials argument: {cred_expr}")
    out: list[dict[str, Any]] = []
    for item in items:
        if not isinstance(item, CallExpr):
            raise TranslationError(f"unsupported credential binding: {item}")
        name = item.name
        named = item.args.named
        if name in ("string", "file"):
            cid_expr = named.get("credentialsId")
            var_expr = named.get("variable")
            if cid_expr is None or var_expr is None:
                raise TranslationError(f"incomplete {name} credential binding")
            kind = "secret_text" if name == "string" else "secret_file"
            out.append({
                "id": cred_ref(cid_expr, ctx),
                "env": require_plain(var_expr, "credential variable"),
                "kind": kind,
            })
        elif name == "usernamePassword":
            cid_expr = named.get("credentialsId")
            user_expr = named.get("usernameVariable")
            pass_expr = named.get("passwordVariable")
            if cid_expr is None or user_expr is None or pass_expr is None:
                raise TranslationError("incomplete usernamePassword credential binding")
            out.append({
                "id": cred_ref(cid_expr, ctx),
                "username_env": require_plain(user_expr, "credential username variable"),
                "password_env": require_plain(pass_expr, "credential password variable"),
                "kind": "username_password",
            })
        elif name == "sshUserPrivateKey":
            cid_expr = named.get("credentialsId")
            key_expr = named.get("keyFileVariable")
            if cid_expr is None or key_expr is None:
                raise TranslationError("incomplete sshUserPrivateKey credential binding")
            binding: dict[str, Any] = {
                "id": cred_ref(cid_expr, ctx),
                "key_file_env": require_plain(key_expr, "credential key variable"),
                "kind": "ssh_private_key",
            }
            if named.get("usernameVariable") is not None:
                binding["username_env"] = require_plain(named["usernameVariable"], "credential username variable")
            out.append(binding)
        else:
            raise TranslationError(f"unsupported credential binding '{name}'")
    return out


def require_plain(expr: Any, label: str) -> str:
    value = plain_str(expr)
    if value is None:
        raise TranslationError(f"{label} must be a literal string")
    return value


def handle_archive(call: Call, ctx: TranslateCtx) -> None:
    expr = call.args.named.get("artifacts")
    if expr is None and call.args.positional:
        expr = call.args.positional[0]
    if expr is None:
        return
    text = str_value(expr, ctx)
    if text is None:
        raise TranslationError("archiveArtifacts requires a literal pattern")
    for raw in text.split(","):
        pattern = raw.strip()
        if not pattern:
            continue
        pattern = re.sub(r"\$\{[^}]+\}", "*", pattern)
        pattern = pattern.replace(" ", "")
        if pattern:
            if ctx.dir:
                pattern = join_dir(ctx.dir, pattern)
            ctx.artifacts.append(pattern)


def handle_write_file(call: Call, ctx: TranslateCtx, out: list[dict[str, Any]]) -> None:
    file_expr = call.args.named.get("file")
    text_expr = call.args.named.get("text")
    if file_expr is None or text_expr is None:
        raise TranslationError("writeFile requires file and text")
    path = require_plain(file_expr, "writeFile file")
    if isinstance(text_expr, StrExpr):
        content = interpolate_to_shell(text_expr, ctx, for_echo=False, in_double_quote=False)
    else:
        local = lookup_local(text_expr.name, ctx) if isinstance(text_expr, IdentExpr) else None
        if isinstance(local, str):
            content = local
        else:
            raise TranslationError("writeFile text must be a string or known local variable")
    import base64

    payload = base64.b64encode(content.encode()).decode()
    script = f"mkdir -p \"$(dirname {shell_quote(path)})\"\nprintf '%s' {shell_quote(payload)} | base64 --decode > {shell_quote(path)}"
    out.append(make_step(ctx, sh=script))


def dedupe(items: list[str]) -> list[str]:
    seen = set()
    out = []
    for item in items:
        if item not in seen:
            seen.add(item)
            out.append(item)
    return out


# ---------------------------------------------------------------------------
# Job-specific translations
# ---------------------------------------------------------------------------


def _cred(
    cid: str,
    variable: str,
    kind: str | None = None,
    optional: bool = False,
) -> dict[str, Any]:
    binding: dict[str, Any] = {"id": cid, "env": variable}
    if kind:
        binding["kind"] = kind
    if optional:
        binding["optional"] = True
    return binding


def _step(
    sh: str | None = None,
    *,
    name: str | None = None,
    when: str | None = None,
    env: dict[str, str] | None = None,
    credentials: list[dict[str, Any]] | None = None,
    ssh_agent: list[str] | None = None,
    dir: str | None = None,
    git: dict[str, Any] | None = None,
    timeout_secs: int | None = None,
    retries: int | None = None,
) -> dict[str, Any]:
    step: dict[str, Any] = {}
    if sh is not None:
        step["sh"] = textwrap.dedent(sh).strip("\n")
    if git is not None:
        step["git"] = git
    if name:
        step["name"] = name
    if dir:
        step["dir"] = dir
    if env:
        step["env"] = env
    if credentials:
        step["credentials"] = credentials
    if ssh_agent:
        step["ssh_agent"] = ssh_agent
    if when:
        step["when"] = when
    if timeout_secs:
        step["timeout_secs"] = timeout_secs
    if retries:
        step["retries"] = retries
    return step


def _stage(
    name: str,
    *,
    steps: list[dict[str, Any]] | None = None,
    parallel: list[dict[str, Any]] | None = None,
    matrix: dict[str, Any] | None = None,
    when: str | None = None,
) -> dict[str, Any]:
    stage: dict[str, Any] = {"name": name}
    if steps:
        stage["steps"] = steps
    if parallel:
        stage["parallel"] = parallel
    if matrix is not None:
        stage["matrix"] = matrix
    if when:
        stage["when"] = when
    return stage


def _checkout_step(remote: str | None, branch: str | None) -> dict[str, Any]:
    git: dict[str, Any] = {"url": remote}
    if branch:
        git["branch"] = branch
    return _step(git=git, name="Checkout")


def _job(
    name: str,
    stages: list[dict[str, Any]],
    *,
    env: dict[str, str] | None = None,
    parameters: list[dict[str, Any]] | None = None,
    artifacts: list[str] | None = None,
    post: dict[str, list[dict[str, Any]]] | None = None,
    max_concurrent: int | None = None,
) -> dict[str, Any]:
    pipeline: dict[str, Any] = {"stages": stages}
    if env:
        pipeline["env"] = dict(env)
    if artifacts:
        pipeline["artifacts"] = dedupe(artifacts)
    if post:
        clean = {key: value for key, value in post.items() if value}
        if clean:
            pipeline["post"] = clean
    job: dict[str, Any] = {
        "name": name,
        "pipeline": pipeline,
        "parameters": parameters or [],
    }
    if max_concurrent:
        job["max_concurrent"] = max_concurrent
    return job


def translate_averto(job_name: str, remote: str | None, branch: str | None) -> PipelineResult:
    bindings = [
        _cred("prod-database-url-averto", "DATABASE_URL"),
        _cred("prod-backend-origin-averto", "BACKEND_ORIGIN"),
        _cred("cloudflare-api-token", "CLOUDFLARE_API_TOKEN"),
        _cred("prod-google-client-id-averto", "GOOGLE_CLIENT_ID"),
        _cred("prod-google-client-secret-averto", "GOOGLE_CLIENT_SECRET"),
        _cred("prod-session-secret-averto", "JWT_SECRET"),
    ]
    redirect = {"GOOGLE_REDIRECT_URL": "https://wwr.truvis.co/callback/google/oauth"}

    def deploy_step(script: str) -> dict[str, Any]:
        return _step(script, credentials=bindings, env=redirect)

    stages = [
        _stage("Checkout", steps=[_checkout_step(remote, branch)]),
        _stage(
            "Backend unit tests / build / frontend deploy",
            steps=[
                _step('echo "[env] job=${JOB_NAME} build=${BUILD_TAG}"'),
                deploy_step("set -eu\n./deploy/build.sh"),
            ],
        ),
        _stage(
            "Transfer artifacts to web1",
            steps=[deploy_step("set -eu\n./deploy/transfer.sh")],
        ),
        _stage(
            "Apply database migrations",
            steps=[deploy_step("set -eu\n./deploy/migrate.sh")],
        ),
        _stage(
            "Activate on web1 (systemd install/restart)",
            steps=[_step("set -eu\n./deploy/activate.sh")],
        ),
        _stage(
            "Health check (prod smoke)",
            steps=[
                _step(
                    "set -eu\n./deploy/check.sh",
                    credentials=[_cred("prod-backend-origin-averto", "BACKEND_ORIGIN")],
                )
            ],
        ),
    ]
    post = {
        "success": [_step("echo 'Pipeline completed successfully.'")],
        "failure": [_step("echo 'Pipeline failed.'")],
    }
    job = _job(job_name, stages, post=post)
    return PipelineResult(job, ["Averto job-specific translation built"], [])


def translate_mauriciootta(job_name: str, remote: str | None, branch: str | None) -> PipelineResult:
    env_when = (
        "env.DEPLOY_ENV == 'production' || env.DEPLOY_ENV == 'develop' "
        "|| env.DEPLOY_ENV == 'staging'"
    )
    preview_when = "env.DEPLOY_ENV == 'preview'"
    devstage_when = "env.DEPLOY_ENV == 'develop' || env.DEPLOY_ENV == 'staging'"
    prod_when = "env.DEPLOY_ENV == 'production'"
    nonprod_when = "env.DEPLOY_ENV != 'production'"
    ssh_key = "brain-jenkins-private-key"

    resolve_env_script = r'''
set -eu
command -v touch >/dev/null 2>&1
touch "$RUSTKINS_ENV_FILE"
branch="${BRANCH_NAME:-}"
if [ -z "$branch" ]; then
  branch="$(git rev-parse --abbrev-ref HEAD)"
fi
out="$(./devops/resolve-deploy-env.sh "$branch")"
tmp="$(mktemp)"
cleanup_tmp() { rm -f "$tmp"; }
trap cleanup_tmp EXIT
while IFS= read -r line; do
  case "$line" in
    export\ *)
      rest="${line#export }"
      key="${rest%%=*}"
      value="${rest#*=}"
      case "$value" in
        \'*\') value="${value#\'}"; value="${value%\'}" ;;
      esac
      if [ -n "$key" ]; then
        printf '%s=%s\n' "$key" "$value" >> "$tmp"
      fi
      ;;
  esac
done <<EOF
$out
EOF
if ! grep -q '^DEPLOY_ENV=' "$tmp"; then
  echo "resolve-deploy-env.sh did not produce DEPLOY_ENV" >&2
  exit 1
fi
cat "$tmp" >> "$RUSTKINS_ENV_FILE"
DEPLOY_ENV="$(sed -n 's/^DEPLOY_ENV=//p' "$tmp" | tail -n1)"
echo "DEPLOY_ENV=${DEPLOY_ENV} BRANCH=${branch}"
if [ "$DEPLOY_ENV" = "preview" ]; then
  ./devops/check-preview-branch-uniqueness.sh "$branch"
fi
'''

    provision_db_script = r'''
set -eu
touch "$RUSTKINS_ENV_FILE"
out="$(./devops/provision-preview-db.sh)"
while IFS= read -r line; do
  case "$line" in
    export\ *)
      rest="${line#export }"
      key="${rest%%=*}"
      value="${rest#*=}"
      case "$value" in
        \'*\') value="${value#\'}"; value="${value%\'}" ;;
      esac
      if [ -n "$key" ]; then
        printf '%s=%s\n' "$key" "$value" >> "$RUSTKINS_ENV_FILE"
      fi
      ;;
  esac
done <<EOF
$out
EOF
if ! grep -q '^PREVIEW_DATABASE_URL=' "$RUSTKINS_ENV_FILE"; then
  echo "provision-preview-db.sh did not emit PREVIEW_DATABASE_URL" >&2
  exit 1
fi
'''

    prod_worker_bindings = [
        _cred("cloudflare-api-token-mso", "CLOUDFLARE_API_TOKEN"),
        _cred("prod-jwt-secret-mauriciootta-com-website", "SESSION_SECRET"),
        _cred("prod-google-client-id-tmauriciotta-com-website", "GOOGLE_CLIENT_ID"),
        _cred("prod-google-client-secret-mauriciootta-com-website", "GOOGLE_CLIENT_SECRET"),
        _cred("prod-admin-emails-mauriciootta-com-website", "ADMIN_EMAILS"),
    ]
    prod_worker_optional_bindings = [
        _cred("prod-media-api-token-mauriciootta-com-website", "MEDIA_API_TOKEN", optional=True),
        _cred("prod-facebook-app-id-mauriciootta-com-website", "FACEBOOK_APP_ID", optional=True),
        _cred("prod-facebook-app-secret-mauriciootta-com-website", "FACEBOOK_APP_SECRET", optional=True),
    ]
    preview_nginx_env = {
        "PREVIEW_API_SUBDOMAIN": "api.dev.mauriciootta.com",
        "PREVIEW_API_CERT_NAME": "dev.mauriciootta.com",
    }
    preview_backend_bindings = [
        _cred("prod-media-api-token-mauriciootta-com-website", "MEDIA_API_TOKEN"),
    ]
    preview_deploy_worker_bindings = [
        _cred("cloudflare-api-token-mso", "CLOUDFLARE_API_TOKEN"),
        _cred("cloudflare-zone-id-mauriciootta-com", "CLOUDFLARE_ZONE_ID"),
        _cred("preview-basic-auth-username", "PREVIEW_BASIC_AUTH_USERNAME"),
        _cred("preview-basic-auth-password", "PREVIEW_BASIC_AUTH_PASSWORD"),
        _cred("develop-jwt-secret-mauriciootta-com-website", "SESSION_SECRET"),
    ]

    stages = [
        _stage("Checkout", steps=[_checkout_step(remote, branch)]),
        _stage("Resolve Deploy Env", steps=[_step(resolve_env_script)]),
        _stage("Install Dependencies", steps=[_step("npm install", dir="frontend")]),
        _stage(
            "Test",
            parallel=[
                _stage("Test Backend", steps=[_step("./scripts/test_backend.sh")]),
                _stage("Test Frontend", steps=[_step("./scripts/test_frontend.sh")]),
            ],
        ),
        _stage(
            "Build",
            parallel=[
                _stage(
                    "Build Frontend",
                    steps=[_step("npm run build", dir="frontend")],
                ),
                _stage(
                    "Build Backend - AMD64",
                    steps=[_step("./scripts/build_backend.sh amd64")],
                ),
                _stage(
                    "Build Backend - ARM64",
                    steps=[_step("./scripts/build_backend.sh arm64")],
                ),
            ],
        ),
        _stage(
            "Env: Migrate DB",
            when=env_when,
            steps=[
                _step(
                    "./devops/migrate-env-db.sh",
                    credentials=[_cred("env.ENV_DB_CREDENTIAL_ID", "DATABASE_URL")],
                )
            ],
        ),
        _stage(
            "Env: Deploy Backend",
            when=env_when,
            steps=[
                _step(
                    "./devops/deploy-env-backend.sh",
                    when=prod_when,
                    ssh_agent=[ssh_key],
                    credentials=[
                        _cred("env.ENV_DB_CREDENTIAL_ID", "DATABASE_URL"),
                        _cred("prod-media-api-token-mauriciootta-com-website", "MEDIA_API_TOKEN"),
                        _cred("prod-media-storage-dir-mauriciootta-com-website", "MEDIA_STORAGE_DIR"),
                    ],
                ),
                _step(
                    "./devops/deploy-env-backend.sh",
                    when=nonprod_when,
                    ssh_agent=[ssh_key],
                    credentials=[_cred("env.ENV_DB_CREDENTIAL_ID", "DATABASE_URL")],
                    env={"MEDIA_API_TOKEN": "placeholder-not-configured"},
                ),
            ],
        ),
        _stage(
            "Env: Deploy Worker",
            when=env_when,
            steps=[
                _step(
                    'export COMMIT_HASH="$(git rev-parse --short HEAD)"\n./devops/deploy-env-frontend.sh',
                    when=prod_when,
                    credentials=prod_worker_bindings + prod_worker_optional_bindings,
                ),
                _step(
                    'export COMMIT_HASH="$(git rev-parse --short HEAD)"\n./devops/deploy-env-frontend.sh',
                    when=nonprod_when,
                    credentials=[_cred("cloudflare-api-token-mso", "CLOUDFLARE_API_TOKEN")],
                ),
            ],
        ),
        _stage(
            "Env: Configure Cloudflare Route",
            when=devstage_when,
            steps=[
                _step(
                    'export ROUTE_PATTERN="${ENV_FRONTEND_HOST}/*"\nexport ROUTE_WORKER_NAME="${ENV_WORKER_NAME}"\n./devops/configure-cloudflare-route.sh',
                    credentials=[
                        _cred("cloudflare-api-token-mso", "CLOUDFLARE_API_TOKEN"),
                        _cred("cloudflare-zone-id-mauriciootta-com", "CLOUDFLARE_ZONE_ID"),
                    ],
                )
            ],
        ),
        _stage(
            "Env: Smoke Test",
            when=env_when,
            steps=[_step("./devops/smoke-test-env.sh")],
        ),
        _stage(
            "Preview: Provision DB",
            when=preview_when,
            steps=[
                _step(
                    provision_db_script,
                    credentials=[_cred("develop-database-url-mauriciootta-com-website", "DATABASE_URL")],
                )
            ],
        ),
        _stage(
            "Preview: Migrate (preview DB)",
            when=preview_when,
            steps=[
                _step(
                    'export DATABASE_URL="${PREVIEW_DATABASE_URL}"\n./devops/migrate-env-db.sh'
                )
            ],
        ),
        _stage(
            "Preview: Configure Nginx",
            when=preview_when,
            steps=[
                _step(
                    "./devops/configure-nginx-preview-container.sh",
                    env=preview_nginx_env,
                    ssh_agent=[ssh_key],
                ),
                _step(
                    "./devops/configure-nginx-api-preview.sh",
                    env=preview_nginx_env,
                    ssh_agent=[ssh_key],
                ),
            ],
        ),
        _stage(
            "Preview: Deploy Backend",
            when=preview_when,
            steps=[
                _step(
                    'export DATABASE_URL="${PREVIEW_DATABASE_URL}"\n./devops/deploy-preview-backend.sh',
                    ssh_agent=[ssh_key],
                    credentials=preview_backend_bindings,
                ),
                _step(
                    'export DATABASE_URL="${PREVIEW_DATABASE_URL}"\n./devops/register-nginx-preview-branch.sh',
                    ssh_agent=[ssh_key],
                    credentials=preview_backend_bindings,
                ),
            ],
        ),
        _stage(
            "Preview: Configure Cloudflare",
            when=preview_when,
            steps=[
                _step(
                    "./devops/configure-cloudflare-preview-dns.sh",
                    credentials=[
                        _cred("cloudflare-api-token-mso", "CLOUDFLARE_API_TOKEN"),
                        _cred("cloudflare-zone-id-mauriciootta-com", "CLOUDFLARE_ZONE_ID"),
                        _cred("preview-api-origin-ipv4-mauriciootta-com", "PREVIEW_API_ORIGIN_IPV4"),
                    ],
                )
            ],
        ),
        _stage(
            "Preview: Deploy Worker",
            when=preview_when,
            steps=[
                _step(
                    'export COMMIT_HASH="$(git rev-parse --short HEAD)"\n./devops/deploy-preview-frontend.sh',
                    credentials=preview_deploy_worker_bindings,
                ),
                _step(
                    "./devops/configure-cloudflare-routes.sh",
                    credentials=preview_deploy_worker_bindings,
                ),
            ],
        ),
        _stage(
            "Preview: Smoke Test",
            when=preview_when,
            steps=[
                _step(
                    "./devops/smoke-test-preview.sh",
                    credentials=[
                        _cred("preview-basic-auth-username", "PREVIEW_BASIC_AUTH_USERNAME"),
                        _cred("preview-basic-auth-password", "PREVIEW_BASIC_AUTH_PASSWORD"),
                    ],
                )
            ],
        ),
    ]

    success_script = r'''
if [ "${DEPLOY_ENV:-}" = "preview" ]; then
  echo "Preview deployment successful!"
  echo "  frontend: ${PREVIEW_FRONTEND_URL:-}"
  echo "  API:      ${PREVIEW_API_URL:-}"
else
  echo "${DEPLOY_ENV:-} deployment successful!"
  echo "  frontend: ${ENV_FRONTEND_URL:-} (Worker ${ENV_WORKER_NAME:-})"
  echo "  API:      ${ENV_API_URL:-} (host ${ENV_HOST:-}, service ${ENV_SERVICE_NAME:-})"
fi
'''
    post = {
        "success": [_step(success_script)],
        "failure": [_step("echo 'Deployment failed!'")],
        "always": [_step("ls -lah backend/bin/ || true")],
    }
    job = _job(
        job_name,
        stages,
        artifacts=[
            "backend/bin/facebook-import-*",
            "backend/coverage.out",
            "backend/coverage.html",
        ],
        post=post,
    )
    return PipelineResult(
        job,
        ["MauricioOtta job-specific translation built (uses runtime env file; optional worker secrets skip when missing)"],
        [],
    )


def translate_simple_social_program(
    program: list[Any],
    job_name: str,
    remote: str | None,
    branch: str | None,
) -> PipelineResult:
    return translate_program(program, job_name, remote, branch, None)


def translate_homelab(
    program: list[Any],
    job_name: str,
    remote: str | None,
    branch: str | None,
) -> PipelineResult:
    pipeline_call = find_pipeline_call(program)
    base_ctx = TranslateCtx(job_name=job_name, remote=remote, branch=branch)
    stages_by_name: dict[str, Call] = {}
    for stmt in pipeline_call.body or []:
        if isinstance(stmt, Call) and stmt.name == "environment":
            for entry in stmt.body or []:
                if isinstance(entry, Assign):
                    value = plain_str(entry.value)
                    if value is not None:
                        base_ctx.env[entry.target] = value
        if isinstance(stmt, Call) and stmt.name == "stages":
            for stage_call in stmt.body or []:
                if isinstance(stage_call, Call) and stage_call.name == "stage":
                    stage_name = plain_str(stage_call.args.positional[0]) if stage_call.args.positional else None
                    if stage_name:
                        stages_by_name[stage_name] = stage_call

    def auto(name: str) -> dict[str, Any]:
        translated = translate_stage(stages_by_name[name], base_ctx, None)
        return translated[0]

    def stage_scripts(name: str) -> list[str]:
        scripts: list[str] = []

        def walk(items: list[Any] | None) -> None:
            for item in items or []:
                if isinstance(item, Call):
                    if item.name == "sh":
                        expr = item.args.named.get("script")
                        if expr is None and item.args.positional:
                            expr = item.args.positional[0]
                        if isinstance(expr, StrExpr):
                            scripts.append(
                                interpolate_to_shell(expr, base_ctx, for_echo=False, in_double_quote=False)
                            )
                        else:
                            raise TranslationError(f"cannot extract sh script from Homelab stage '{name}'")
                    if item.body:
                        walk(item.body)
                elif isinstance(item, If):
                    walk(item.then_body)
                    walk(item.else_body)
                elif isinstance(item, For):
                    walk(item.body)
                elif isinstance(item, Try):
                    walk(item.body)

        stage_call = stages_by_name[name]
        walk(stage_call.body)
        return scripts

    ssh_agent = ["brain-jenkins-private-key"]

    build_tools_script = r'''
set -eu
build_one() {
  tool="$1"
  goos="$2"
  goarch="$3"
  if [ "$tool" = "dbtool" ]; then
    GOOS="$goos" GOARCH="$goarch" go build -tags dbtool -o "../${tool}-${goos}-${goarch}" "./${tool}"
  else
    GOOS="$goos" GOARCH="$goarch" go build -o "../${tool}-${goos}-${goarch}" "./${tool}"
  fi
}
build_one dbtool linux amd64
build_one dbtool linux arm
build_one dbtool linux arm64
build_one env-anonymizer linux amd64
build_one env-anonymizer linux arm
build_one env-anonymizer linux arm64
build_one cloudflare-backup linux amd64
build_one publicip linux amd64
build_one nginx-watcher linux amd64
build_one nginx-watcher darwin arm64
build_one pg-watcher linux amd64
build_one pg-watcher darwin arm64
'''

    connectivity_script = r'''
set -eu
touch "$RUSTKINS_ENV_FILE"
reachable=""
resolved=""
add_reachable() {
  reachable="${reachable:+$reachable,}$1"
  resolved="${resolved:+$resolved,}$1=$2"
}
check_host() {
  host="$1"
  port="$2"
  ts="${3:-}"
  if ssh -o ConnectTimeout=5 -o BatchMode=yes -p "$port" "grimlock@$host" true; then
    echo "Host $host is reachable"
    add_reachable "$host" "$host"
  elif [ -n "$ts" ] && ssh -o ConnectTimeout=5 -o BatchMode=yes -p "$port" "grimlock@$ts" true; then
    echo "Host $host is reachable via Tailscale ($ts)"
    add_reachable "$host" "$ts"
  else
    echo "Warning: Host $host is unreachable (skipping)"
  fi
}
check_host brain 22040
check_host pinky 22050
check_host crash 22
check_host zenbook 22070
check_host book14 22 b14
check_host book16 22 b16
check_host rpi3 22
check_host rpi4 22010
{
  printf 'REACHABLE_HOSTS=%s\n' "$reachable"
  printf 'RESOLVED_HOSTS=%s\n' "$resolved"
} >> "$RUSTKINS_ENV_FILE"
echo "Reachable hosts: $reachable"
'''

    deploy_tools_script = r'''
set -eu
host_reachable() {
  case ",${REACHABLE_HOSTS:-}," in
    *",$1,"*) return 0 ;;
    *) return 1 ;;
  esac
}
resolved_for() {
  printf '%s\n' "${RESOLVED_HOSTS:-}" | tr ',' '\n' | sed -n "s/^$1=//p" | head -n 1
}
host_port() {
  case "$1" in
    brain) echo 22040 ;;
    pinky) echo 22050 ;;
    zenbook) echo 22070 ;;
    rpi3) echo 22 ;;
    rpi4) echo 22010 ;;
    *) echo 22 ;;
  esac
}
host_os() {
  case "$1" in
    book14|book16) echo darwin ;;
    *) echo linux ;;
  esac
}
host_arch() {
  case "$1" in
    rpi3) echo arm ;;
    rpi4|book14|book16) echo arm64 ;;
    *) echo amd64 ;;
  esac
}
host_has_prefix() {
  case "$1" in
    book14|book16) return 0 ;;
    *) return 1 ;;
  esac
}
default_path() {
  case "$1" in
    dbtool) echo "$DBTOOL_INSTALL_PATH" ;;
    cloudflare-backup) echo "$CLOUDFLARE_BACKUP_INSTALL_PATH" ;;
    publicip) echo "$PUBLICIP_INSTALL_PATH" ;;
    env-anonymizer) echo "$ENV_ANONYMIZER_INSTALL_PATH" ;;
    nginx-watcher) echo "$NGINX_WATCHER_INSTALL_PATH" ;;
    pg-watcher) echo "$PG_WATCHER_INSTALL_PATH" ;;
    *) echo "/usr/local/bin/$1" ;;
  esac
}
deploy_tool() {
  tool="$1"
  host="$2"
  if ! host_reachable "$host"; then
    echo "Skipping deploy ${tool} to ${host} (unreachable)"
    return 0
  fi
  sshHost="$(resolved_for "$host")"
  sshHost="${sshHost:-$host}"
  goos="$(host_os "$host")"
  goarch="$(host_arch "$host")"
  user=grimlock
  port="$(host_port "$host")"
  binary="${tool}-${goos}-${goarch}"
  if host_has_prefix "$host"; then
    remotePath="~/.local/bin/${tool}"
    echo "Deploying ${tool} to ${host} (user-local via ${sshHost})..."
    ssh -p "$port" "${user}@${sshHost}" "mkdir -p ~/.local/bin"
    scp -P "$port" -p "$binary" "${user}@${sshHost}:${remotePath}"
    ssh -p "$port" "${user}@${sshHost}" "chmod +x ${remotePath}"
    echo "Deployed ${tool} to ${host} at ${remotePath}"
  else
    installPath="$(default_path "$tool")"
    echo "Deploying ${tool} to ${host} (via ${sshHost})..."
    ssh -p "$port" "${user}@${sshHost}" "sudo mkdir -p \$(dirname ${installPath})"
    scp -P "$port" -p "$binary" "${user}@${sshHost}:/tmp/${tool}"
    ssh -p "$port" "${user}@${sshHost}" "sudo mv /tmp/${tool} ${installPath} && sudo chmod +x ${installPath}"
    echo "Deployed ${tool} to ${host} at ${installPath}"
  fi
}
deploy_tool dbtool brain
deploy_tool dbtool pinky
deploy_tool dbtool crash
deploy_tool dbtool rpi3
deploy_tool dbtool rpi4
deploy_tool env-anonymizer brain
deploy_tool env-anonymizer pinky
deploy_tool env-anonymizer crash
deploy_tool env-anonymizer rpi3
deploy_tool env-anonymizer rpi4
deploy_tool cloudflare-backup crash
deploy_tool publicip crash
deploy_tool nginx-watcher crash
deploy_tool nginx-watcher book14
deploy_tool nginx-watcher book16
deploy_tool pg-watcher crash
deploy_tool pg-watcher book14
deploy_tool pg-watcher book16
deploy_tool pg-watcher zenbook
'''

    verify_dbtool_script = r'''
set -eu
host_reachable() {
  case ",${REACHABLE_HOSTS:-}," in
    *",$1,"*) return 0 ;;
    *) return 1 ;;
  esac
}
resolved_for() {
  printf '%s\n' "${RESOLVED_HOSTS:-}" | tr ',' '\n' | sed -n "s/^$1=//p" | head -n 1
}
host_port() {
  case "$1" in
    brain) echo 22040 ;;
    pinky) echo 22050 ;;
    zenbook) echo 22070 ;;
    rpi3) echo 22 ;;
    rpi4) echo 22010 ;;
    *) echo 22 ;;
  esac
}
for host in brain pinky crash rpi3 rpi4; do
  if ! host_reachable "$host"; then
    echo "Skipping verify dbtool on ${host} (unreachable)"
    continue
  fi
  sshHost="$(resolved_for "$host")"
  sshHost="${sshHost:-$host}"
  port="$(host_port "$host")"
  echo "Verifying dbtool on ${host}..."
  ssh -p "$port" "grimlock@${sshHost}" "$DBTOOL_INSTALL_PATH --version"
done
'''

    verify_env_anonymizer_script = r'''
set -eu
host_reachable() {
  case ",${REACHABLE_HOSTS:-}," in
    *",$1,"*) return 0 ;;
    *) return 1 ;;
  esac
}
resolved_for() {
  printf '%s\n' "${RESOLVED_HOSTS:-}" | tr ',' '\n' | sed -n "s/^$1=//p" | head -n 1
}
host_port() {
  case "$1" in
    brain) echo 22040 ;;
    pinky) echo 22050 ;;
    zenbook) echo 22070 ;;
    rpi3) echo 22 ;;
    rpi4) echo 22010 ;;
    *) echo 22 ;;
  esac
}
for host in brain pinky crash rpi3 rpi4; do
  if ! host_reachable "$host"; then
    echo "Skipping verify env-anonymizer on ${host} (unreachable)"
    continue
  fi
  sshHost="$(resolved_for "$host")"
  sshHost="${sshHost:-$host}"
  port="$(host_port "$host")"
  echo "Verifying env-anonymizer on ${host}..."
  ssh -p "$port" "grimlock@${sshHost}" "$ENV_ANONYMIZER_INSTALL_PATH -h >/dev/null"
done
'''

    def gate_prefix(host: str, fallback: str) -> str:
        var = host.upper() + "_SSH_HOST"
        return textwrap.dedent(
            f'''
            set -eu
            reachable=false
            case ",${{REACHABLE_HOSTS:-}}," in *",{host},"*) reachable=true ;; esac
            if [ "$reachable" != "true" ]; then
              echo "Skipping {host} deployment (unreachable)"
              exit 0
            fi
            {var}="$(printf '%s\\n' "${{RESOLVED_HOSTS:-}}" | tr ',' '\\n' | sed -n 's/^{host}=//p' | head -n 1)"
            if [ -z "${{{var}:-}}" ]; then {var}={fallback}; fi
            export {var}
            '''
        ).lstrip("\n")

    book14_scripts = stage_scripts("Deploy wildcard nginx and DNS updater to book14")
    book16_scripts = stage_scripts("Deploy wildcard nginx to book16")
    n8n_scripts = stage_scripts("Deploy n8n to crash")
    if not book14_scripts or not book16_scripts or not n8n_scripts:
        raise TranslationError("could not extract Homelab deployment shell scripts")

    pg_watcher_script = r'''
set -eu
set +x
host_reachable() {
  case ",${REACHABLE_HOSTS:-}," in
    *",$1,"*) return 0 ;;
    *) return 1 ;;
  esac
}
resolved_for() {
  printf '%s\n' "${RESOLVED_HOSTS:-}" | tr ',' '\n' | sed -n "s/^$1=//p" | head -n 1
}
secret_dir="$(mktemp -d)"
config_file=""
cleanup() { rm -rf "$secret_dir" ${config_file:+"$config_file"}; }
trap cleanup EXIT
for host in crash book14 book16 zenbook; do
  if ! host_reachable "$host"; then
    echo "Skipping pg-watcher deployment to ${host} (unreachable)"
    continue
  fi
  sshHost="$(resolved_for "$host")"
  sshHost="${sshHost:-$host}"
  user=grimlock
  isLinux=true
  port=22
  case "$host" in
    zenbook) port=22070 ;;
    book14|book16) isLinux=false ;;
  esac
  config_file="/tmp/pg-watcher-config-${host}.env"
  etcd_secret() {
    bash scripts/etcd-secret.sh "$1"
  }
  PG_SUPERUSER_PASSWORD="$(etcd_secret pg-superuser-password)"
  PG_REPLICATION_PASSWORD="$(etcd_secret pg-replication-password)"
  etcd_secret nginx-watcher-google-service-account > "${secret_dir}/service-account.json"
  if [ "$isLinux" = "true" ]; then
    confDir="$PG_WATCHER_CONF_DIR"
    echo "==> Setting up pg-watcher config on ${host} (via ${sshHost})"
    ssh -p "$port" "${user}@${sshHost}" "sudo mkdir -p ${confDir} && sudo chown root:${user} ${confDir} && sudo chmod 750 ${confDir}"
    echo "==> Deploying service account JSON key from etcd"
    scp -P "$port" "${secret_dir}/service-account.json" "${user}@${sshHost}:/tmp/pg-watcher-sa.json"
    ssh -p "$port" "${user}@${sshHost}" "sudo mv /tmp/pg-watcher-sa.json ${confDir}/service-account.json && sudo chown root:${user} ${confDir}/service-account.json && sudo chmod 640 ${confDir}/service-account.json"
    echo "==> Generating config.env"
    cat > "$config_file" <<PGEOF
SPREADSHEET_ID=${SPREADSHEET_ID:-1mRk5bK6_StXDbpa366cUQqIIxs5Mcg-0vmGr6XowExs}
GOOGLE_APPLICATION_CREDENTIALS=${confDir}/service-account.json
SHEET_RANGE=A1:Z1000
PG_HOST=localhost
PG_PORT=${PG_WATCHER_PG_PORT:-54181}
PG_USER=postgres
PG_PASSWORD=${PG_SUPERUSER_PASSWORD}
PG_SSLMODE=disable
POLL_INTERVAL=60s
DRY_RUN=0
PG_NODE_NAME=${host}
PG_NODES=crash:192.168.68.180:54181,book14:192.168.70.14:54181,book16:192.168.70.16:54181,zenbook:192.168.70.70:54181
PG_REPLICATION_USER=replicator
PG_REPLICATION_PASSWORD=${PG_REPLICATION_PASSWORD}
PG_SETTINGS=max_replication_slots=50,max_wal_senders=50,max_logical_replication_workers=20,max_sync_workers_per_subscription=5,max_active_replication_origins=30,max_worker_processes=32
PG_RESTART_CMD=docker restart postgres-18-multi
PGEOF
    scp -P "$port" "$config_file" "${user}@${sshHost}:/tmp/pg-watcher-config-${host}.env"
    ssh -p "$port" "${user}@${sshHost}" "sudo mv /tmp/pg-watcher-config-${host}.env ${confDir}/config.env && sudo chown root:${user} ${confDir}/config.env && sudo chmod 640 ${confDir}/config.env"
    rm -f "$config_file"
    echo "==> Installing systemd unit"
    scp -P "$port" devops/systemd/pg-watcher.service "${user}@${sshHost}:/tmp/pg-watcher.service"
    ssh -p "$port" "${user}@${sshHost}" "sudo mv /tmp/pg-watcher.service /etc/systemd/system/pg-watcher.service && sudo chmod 644 /etc/systemd/system/pg-watcher.service && sudo systemctl daemon-reload"
    echo "==> Enabling and restarting pg-watcher"
    ssh -p "$port" "${user}@${sshHost}" "sudo systemctl enable --now pg-watcher && sudo systemctl restart pg-watcher"
  else
    echo "==> Setting up pg-watcher config on ${host} (macOS - launchd, via ${sshHost})"
    ssh -p "$port" "${user}@${sshHost}" "mkdir -p ~/.config/pg-watcher ~/Library/LaunchAgents"
    echo "==> Deploying service account JSON key from etcd"
    scp -P "$port" "${secret_dir}/service-account.json" "${user}@${sshHost}:~/.config/pg-watcher/service-account.json"
    ssh -p "$port" "${user}@${sshHost}" "chmod 600 ~/.config/pg-watcher/service-account.json"
    echo "==> Generating config.env"
    cat > "$config_file" <<PGEOF
SPREADSHEET_ID=${SPREADSHEET_ID:-1mRk5bK6_StXDbpa366cUQqIIxs5Mcg-0vmGr6XowExs}
GOOGLE_APPLICATION_CREDENTIALS=~/.config/pg-watcher/service-account.json
SHEET_RANGE=A1:Z1000
PG_HOST=localhost
PG_PORT=${PG_WATCHER_PG_PORT:-54181}
PG_USER=postgres
PG_PASSWORD=${PG_SUPERUSER_PASSWORD}
PG_SSLMODE=disable
POLL_INTERVAL=60s
DRY_RUN=0
PG_NODE_NAME=${host}
PG_NODES=crash:192.168.68.180:54181,book14:192.168.70.14:54181,book16:192.168.70.16:54181,zenbook:192.168.70.70:54181
PG_REPLICATION_USER=replicator
PG_REPLICATION_PASSWORD=${PG_REPLICATION_PASSWORD}
PG_SETTINGS=max_replication_slots=50,max_wal_senders=50,max_logical_replication_workers=20,max_sync_workers_per_subscription=5,max_active_replication_origins=30,max_worker_processes=32
PG_RESTART_CMD=docker restart postgres-18-multi
PGEOF
    scp -P "$port" "$config_file" "${user}@${sshHost}:~/.config/pg-watcher/config.env"
    ssh -p "$port" "${user}@${sshHost}" "chmod 600 ~/.config/pg-watcher/config.env"
    rm -f "$config_file"
    echo "==> Deploying wrapper script and launchd plist"
    scp -P "$port" devops/pg-watcher/pg-watcher-wrapper.sh "${user}@${sshHost}:~/.config/pg-watcher/pg-watcher-wrapper.sh"
    ssh -p "$port" "${user}@${sshHost}" "chmod +x ~/.config/pg-watcher/pg-watcher-wrapper.sh"
    scp -P "$port" devops/pg-watcher/com.portnumber53.pg-watcher.plist "${user}@${sshHost}:~/Library/LaunchAgents/com.portnumber53.pg-watcher.plist"
    echo "==> Loading launchd agent"
    ssh -p "$port" "${user}@${sshHost}" 'launchctl unload ~/Library/LaunchAgents/com.portnumber53.pg-watcher.plist 2>/dev/null || true'
    ssh -p "$port" "${user}@${sshHost}" 'launchctl load -w ~/Library/LaunchAgents/com.portnumber53.pg-watcher.plist'
  fi
  config_file=""
done
'''

    postgres_nodes_script = r'''
set -eu
pg_enabled="$(printf '%s' "${PG_MULTI_ENABLED:-0}" | tr '[:upper:]' '[:lower:]')"
case "$pg_enabled" in
  true|1|yes) ;;
  *)
    echo "PostgreSQL multi-node deployment is disabled (PG_MULTI_ENABLED=${PG_MULTI_ENABLED:-0}), skipping"
    exit 0
    ;;
esac
limit=""
for host in crash book14 book16 zenbook; do
  case ",${REACHABLE_HOSTS:-}," in
    *",$host,"*) limit="${limit:+$limit,}$host" ;;
  esac
done
if [ -z "$limit" ]; then
  echo "No PostgreSQL nodes are reachable, skipping"
  exit 0
fi
echo "Deploying PostgreSQL to reachable nodes: ${limit}"
ansible-playbook ansible/playbooks/pg_multi.yml --limit "$limit"
'''

    n8n_gate = textwrap.dedent(
        r'''
        set -eu
        reachable=false
        case ",${REACHABLE_HOSTS:-}," in *",crash,"*) reachable=true ;; esac
        if [ "$reachable" != "true" ]; then
          echo "Skipping n8n deployment (crash unreachable)"
          exit 0
        fi
        '''
    ).lstrip("\n")

    stages = [
        _stage("Checkout", steps=[_checkout_step(remote, branch)]),
        auto("Test"),
        _stage("Build Tools", steps=[_step(build_tools_script, dir="tools")]),
        auto("Build Backend"),
        _stage(
            "Check Host Connectivity",
            steps=[_step(connectivity_script, ssh_agent=ssh_agent)],
        ),
        _stage("Deploy Tools", steps=[_step(deploy_tools_script, ssh_agent=ssh_agent)]),
        auto("Install publicip timer on crash"),
        _stage("Verify dbtool", steps=[_step(verify_dbtool_script, ssh_agent=ssh_agent)]),
        _stage(
            "Verify env-anonymizer",
            steps=[_step(verify_env_anonymizer_script, ssh_agent=ssh_agent)],
        ),
        auto("Deploy nginx-watcher to crash"),
        _stage(
            "Deploy wildcard nginx and DNS updater to book14",
            steps=[
                _step(
                    gate_prefix("book14", "b14") + "\n" + book14_scripts[0],
                    ssh_agent=ssh_agent,
                    credentials=[_cred("cloudflare-api-token", "CLOUDFLARE_API_TOKEN")],
                )
            ],
        ),
        _stage(
            "Deploy wildcard nginx to book16",
            steps=[
                _step(
                    gate_prefix("book16", "b16") + "\n" + book16_scripts[0],
                    ssh_agent=ssh_agent,
                    credentials=[_cred("cloudflare-api-token", "CLOUDFLARE_API_TOKEN")],
                )
            ],
        ),
        _stage(
            "Deploy pg-watcher to postgres nodes",
            steps=[_step(pg_watcher_script, ssh_agent=ssh_agent)],
        ),
        auto("Deploy Backend to crash"),
        _stage(
            "Deploy n8n to crash",
            steps=[_step(n8n_gate + "\n" + n8n_scripts[0], ssh_agent=ssh_agent)],
        ),
        _stage(
            "Deploy PostgreSQL Nodes",
            steps=[_step(postgres_nodes_script, ssh_agent=ssh_agent)],
        ),
        auto("Ensure Production DNS"),
        auto("Deploy Frontend to Cloudflare"),
    ]
    job = _job(job_name, stages, env=base_ctx.env)
    notes = ["Homelab job-specific translation built (runtime host discovery via env file)"]
    notes.extend(base_ctx.notes)
    return PipelineResult(job, notes, program)


# ---------------------------------------------------------------------------
# Batch import driver
# ---------------------------------------------------------------------------

SKIP_MISSING_SOURCE = {0, 2, 6, 8, 12, 15, 17, 22, 23, 30, 34, 43, 44}
REMOTE_OVERRIDES = {
    18: "git@github.com:PortNumber53-org/CLI-things.git",
    21: "git@gitlab.com:serious-hosting/DellsDanceCenter.git",
    36: "git@github.com:PortNumber53-org/mcp-jira-thing.git",
    40: "git@github.com:PortNumber53-org/NexusLink-Commerce.git",
}


def _normalize_job_name(name: str) -> str:
    normalized = name.strip().replace(" ", "-")
    if not normalized or not re.fullmatch(r"[A-Za-z0-9._-]+", normalized):
        raise TranslationError(f"cannot map Jenkins job name to a Rustkins name: {name!r}")
    return normalized


def _xml_shell_commands(cfg_path: Path) -> list[str]:
    raw = cfg_path.read_text(errors="replace")
    return [html.unescape(m.group(1)) for m in re.finditer(r"<command>(.*?)</command>", raw, re.S)]


def _freestyle_api_sites_job(job_name: str, remote: str) -> dict[str, Any]:
    stages = [
        _stage("Checkout", steps=[_checkout_step(remote, "master")]),
        _stage("Build", steps=[_step("pwd\nls -la")]),
    ]
    return _job(job_name, stages)


def _freestyle_dells_job(job_name: str, remote: str, cfg_dir: Path) -> dict[str, Any]:
    commands = _xml_shell_commands(cfg_dir / "21.xml")
    if len(commands) < 3:
        raise TranslationError("DellsDanceCenter freestyle job has too few shell builders")
    env_cred = [_cred("dellsdancecenter-env", "ENV_FILE", kind="secret_file")]
    stages = [
        _stage("Checkout", steps=[_checkout_step(remote, "master")]),
        _stage(
            "Prepare",
            steps=[_step(commands[0], credentials=env_cred)],
        ),
        _stage(
            "Build Laravel site",
            steps=[_step(commands[1], credentials=env_cred)],
        ),
        _stage(
            "Deploy to web1",
            steps=[_step(commands[2], credentials=env_cred)],
        ),
    ]
    return _job(job_name, stages)


def _summarihub_noop_job(job_name: str, remote: str | None) -> dict[str, Any]:
    stages = []
    if remote:
        stages.append(_stage("Checkout", steps=[_checkout_step(remote, "master")]))
    stages.append(
        _stage(
            "No build steps",
            steps=[_step("echo 'No build steps were configured for this Jenkins job.'")],
        )
    )
    return _job(job_name, stages)


def _go_thing_matrix_job(job_name: str, remote: str | None, cfg_dir: Path) -> dict[str, Any]:
    commands = _xml_shell_commands(cfg_dir / "29.xml")
    if not commands:
        raise TranslationError("Go-Thing matrix job has no shell builder")
    script = commands[0]
    if remote:
        remote = remote.rstrip("/")
    matrix = {
        "axes": [{"name": "TARGET_HOST", "values": ["zero2wa", "zero2wb"]}],
        "stages": [
            _stage("Deploy to target host", steps=[_step(script, timeout_secs=1800)]),
        ],
    }
    stages = []
    if remote:
        stages.append(_stage("Checkout", steps=[_checkout_step(remote, None)]))
    stages.append(_stage("Deploy", matrix=matrix))
    return _job(job_name, stages)


def import_all_jobs(
    map_path: Path,
    cfg_dir: Path,
    jenkinsfiles_dir: Path,
    out_dir: Path,
    report_path: Path | None,
) -> int:
    mapping = json.loads(map_path.read_text())
    out_dir.mkdir(parents=True, exist_ok=True)
    report: list[dict[str, Any]] = []
    failed = 0
    for i in range(len(mapping)):
        entry = mapping[str(i)]
        original_name = entry["name"]
        job_name = _normalize_job_name(original_name)
        if i in SKIP_MISSING_SOURCE:
            report.append({
                "index": i,
                "jenkins_name": original_name,
                "rustkins_name": job_name,
                "status": "skipped",
                "reason": "repository or Jenkinsfile unavailable in Jenkins config",
                "remote": entry.get("remote") or REMOTE_OVERRIDES.get(i),
            })
            continue
        remote = REMOTE_OVERRIDES.get(i) or entry.get("remote")
        branch = entry.get("default_branch") or "master"
        try:
            notes: list[str] = []
            if i == 16:
                job = _freestyle_api_sites_job(job_name, remote)
                notes = ["freestyle shell job translated from config XML"]
            elif i == 21:
                job = _freestyle_dells_job(job_name, remote, cfg_dir)
                notes = ["freestyle Laravel deploy job translated from config XML"]
            elif i == 24:
                job = _summarihub_noop_job(job_name, remote)
                notes = ["Jenkins matrix job without builders preserved as no-op"]
            elif i == 29:
                job = _go_thing_matrix_job(job_name, remote, cfg_dir)
                notes = ["matrix freestyle job translated from config XML"]
            else:
                jf_path = jenkinsfiles_dir / f"{i}.Jenkinsfile"
                if not jf_path.exists():
                    raise TranslationError(f"missing Jenkinsfile {jf_path}")
                text = jf_path.read_text()
                if i == 48:
                    lines = text.splitlines()
                    repaired: list[str] = []
                    for line in lines:
                        if line == "  post {":
                            repaired.append("  }")
                        repaired.append(line)
                    text = "\n".join(repaired)
                program = parse_jenkinsfile(text)
                if i == 7:
                    result = translate_averto(job_name, remote, branch)
                elif i == 35:
                    result = translate_mauriciootta(job_name, remote, branch)
                elif i == 32:
                    result = translate_homelab(program, job_name, remote, branch)
                elif i == 48:
                    result = translate_simple_social_program(program, job_name, remote, branch)
                else:
                    result = translate_program(program, job_name, remote, branch, None)
                job = result.job
                notes = list(result.notes)
                if i == 41:
                    guard = (
                        "if ! command -v flutter >/dev/null 2>&1; then\n"
                        '  echo "Skipping Mobile checks: flutter is not installed"\n'
                        "  exit 0\n"
                        "fi\n"
                    )

                    def patch_mobile(stages: list[dict[str, Any]]) -> None:
                        for stage_item in stages:
                            if stage_item.get("name") == "Mobile checks":
                                stage_item.pop("when", None)
                                for step_item in stage_item.get("steps", []):
                                    step_item.pop("when", None)
                                    if "sh" in step_item:
                                        step_item["sh"] = guard + step_item["sh"]
                            patch_mobile(stage_item.get("parallel", []))

                    patch_mobile(job["pipeline"]["stages"])
                    notes.append(
                        "Mobile checks shell-expression condition converted to runtime skip guard"
                    )
            job["name"] = job_name
            target = out_dir / f"{job_name}.json"
            target.write_text(json.dumps(job, indent=2) + "\n")
            report.append({
                "index": i,
                "jenkins_name": original_name,
                "rustkins_name": job_name,
                "status": "imported",
                "remote": remote,
                "branch": branch,
                "stages": len(job["pipeline"].get("stages", [])),
                "notes": notes,
            })
            print(f"OK {i:2d} {job_name} ({len(job['pipeline'].get('stages', []))} stages)")
        except Exception as error:  # noqa: BLE001 - report every job failure
            failed += 1
            report.append({
                "index": i,
                "jenkins_name": original_name,
                "rustkins_name": job_name,
                "status": "failed",
                "reason": str(error),
                "remote": remote,
            })
            print(f"FAIL {i:2d} {job_name}: {error}", file=sys.stderr)
    if report_path is not None:
        report_path.write_text(json.dumps(report, indent=2) + "\n")
    imported = sum(1 for item in report if item["status"] == "imported")
    skipped = sum(1 for item in report if item["status"] == "skipped")
    print(f"Summary: imported={imported} skipped={skipped} failed={failed}")
    return 1 if failed else 0


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def main() -> int:
    parser = argparse.ArgumentParser(description="Translate a Jenkinsfile into a Rustkins job definition")
    sub = parser.add_subparsers(dest="command", required=True)
    t = sub.add_parser("translate")
    t.add_argument("jenkinsfile")
    t.add_argument("job_name")
    t.add_argument("--repo", default=None)
    t.add_argument("--branch", default=None)
    t.add_argument("--git-credential", default=None)
    t.add_argument("--out", default=None)
    b = sub.add_parser("import-all")
    b.add_argument("--map", default="/tmp/jenkinsfiles_map.json")
    b.add_argument("--cfg-dir", default="/tmp/jenkins_cfg")
    b.add_argument("--jenkinsfiles-dir", default="/tmp/jenkinsfiles")
    b.add_argument("--out", default="rustkins-data/jobs")
    b.add_argument("--report", default="/tmp/rustkins_import_report.json")
    args = parser.parse_args()

    if args.command == "import-all":
        return import_all_jobs(
            Path(args.map),
            Path(args.cfg_dir),
            Path(args.jenkinsfiles_dir),
            Path(args.out),
            Path(args.report) if args.report else None,
        )

    text = Path(args.jenkinsfile).read_text()
    try:
        program = parse_jenkinsfile(text)
        result = translate_program(program, args.job_name, args.repo, args.branch, args.git_credential)
    except TranslationError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    payload = json.dumps(result.job, indent=2)
    if args.out:
        Path(args.out).write_text(payload + "\n")
    else:
        print(payload)
    for note in result.notes:
        print(f"note: {note}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
