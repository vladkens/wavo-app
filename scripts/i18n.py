# Copyright (c) vladkens | MIT License | https://github.com/vladkens/nimbo
# /// script
# requires-python = ">=3.11"
# ///
"""i18n: the strings a Rust app marks with `t!` and `tn!`, kept in one TOML file with every
language side by side (nimbo's own `locales.toml`, or an app's), then checked.

  uv run scripts/i18n.py <locales.toml> <src>...          rewrite the file from the code, check it
  uv run scripts/i18n.py --check <locales.toml> <src>...  check only, the file as it is (CI)

<src> is a Rust file, or a folder of them. The file has a `[plural]` table first, each language's
plural formula (C's, as gettext's `Plural-Forms` has it after `plural=`), whose keys are the file's
languages in their order; then a table per English string, `t!`'s text or `tn!`'s singular,
sorted (casefold, then as is), with a string per language for `t!` or an array of the forms the
formula picks from for `tn!`; a language missing from a table shows the English string:

  [plural]
  de = "n != 1"
  ru = "n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2"

  # Translators: the comment right before the string in the code.
  ["{n} file"]
  de = ["{n} Datei", "{n} Dateien"]
  ru = ["{n} файл", "{n} файла", "{n} файлов"]

The rewrite keeps the comment lines atop the file and `[plural]` as they are, adds an empty table
for each new string, removes those the code no longer has and prints both, and writes the rest in
that order; the comments of the tables are the code's. Then, as `--check` does, it lists what is
wrong and fails: a string missing a language, a plural with another count of forms than its
formula's, a translation whose `{placeholders}` aren't the English ones or whose `{` or `}` is
unbalanced (`{{` and `}}` are braces); `--check` also fails on a file other than the rewrite's.
A plural form the formula takes for fewer than OFTEN counts of 0..1000 (English's one) may leave
out placeholders, as `msgfmt -c` lets it; the others keep `tn!`'s plural's.

The strings are read by a Rust lexer: comments, doc comments and the items behind `#[cfg(test)]`
or `#[cfg(all(test, …))]` are left out (an item ends at the `}` that closes its first `{`, else
at its `;`); a `// Translators: …` comment on the lines right before a string goes with it.
"""

import argparse
import bisect
import re
import sys
import tomllib
from collections import Counter
from dataclasses import dataclass
from pathlib import Path

# An array longer than this on one line goes one form per line.
WIDTH = 100
OFTEN = 5
TAG = "Translators:"


class Error(Exception):
    pass


@dataclass
class Msg:
    plural: str | None
    comments: list[str]
    at: str


# MARK: Rust

ESCAPES = {"n": "\n", "r": "\r", "t": "\t", "\\": "\\", "0": "\0", "'": "'", '"': '"'}
RAW = re.compile(r'[bc]?r(#*)"')
QUOTED = re.compile(r'[bc]?"')
WORD = re.compile(r"\w+")
SPACE = re.compile(r"\s+")


def tokens(src: str):
    """Rust's tokens as (kind, text, line): "str" a string's value, "bytes" a byte or C string's,
    "word" a name or a number, "//" a line comment's text, "p" a mark; the rest is skipped."""
    breaks = [m.start() for m in re.finditer("\n", src)]
    i, n = 0, len(src)
    while i < n:
        if m := SPACE.match(src, i):
            i = m.end()
            continue

        c, at, line = src[i], i, bisect.bisect(breaks, i) + 1
        if src.startswith("//", i):
            end = src.find("\n", i)
            i = n if end < 0 else end
            text = src[at:i]
            if not text.startswith(("///", "//!")) or text.startswith("////"):
                yield "//", text[2:].strip(), line
        elif src.startswith("/*", i):
            i = comment(src, i, line)
        elif m := RAW.match(src, i):
            end = src.find('"' + m[1], m.end())
            if end < 0:
                raise Error(f"{line}: a raw string never ends")
            yield ("bytes" if c in "bc" else "str"), src[m.end() : end], line
            i = end + 1 + len(m[1])
        elif m := QUOTED.match(src, i):
            text, i = string(src, m.end(), line)
            yield ("bytes" if c in "bc" else "str"), text, line
        elif c == "'":
            i = char(src, i)
        elif m := WORD.match(src, i):
            yield "word", m[0], line
            i = m.end()
        else:
            yield "p", c, line
            i += 1


def comment(src: str, i: int, line: int) -> int:
    """The end of the block comment at `i`, nested ones in it."""
    depth, i = 1, i + 2
    while depth:
        if i >= len(src):
            raise Error(f"{line}: a comment never ends")

        if src.startswith("/*", i):
            depth, i = depth + 1, i + 2
        elif src.startswith("*/", i):
            depth, i = depth - 1, i + 2
        else:
            i += 1

    return i


def string(src: str, i: int, line: int) -> tuple[str, int]:
    """The value of the string whose text starts at `i`, and the end of its closing quote."""
    out = []
    while i < len(src):
        c = src[i]
        if c == '"':
            return "".join(out), i + 1

        if c != "\\":
            out.append(c)
            i += 1
            continue

        e = src[i + 1 : i + 2]
        if e in ("\n", "\r"):
            i += 2
            while i < len(src) and src[i] in " \t\r\n":
                i += 1
        elif e == "u":
            end = src.index("}", i)
            out.append(chr(int(src[i + 3 : end], 16)))
            i = end + 1
        elif e == "x":
            out.append(chr(int(src[i + 2 : i + 4], 16)))
            i += 4
        elif e in ESCAPES:
            out.append(ESCAPES[e])
            i += 2
        else:
            raise Error(f"{line}: an escape Rust has not: \\{e}")

    raise Error(f"{line}: a string never ends")


def char(src: str, i: int) -> int:
    """The end of the char literal, lifetime or label at `i`."""
    if src[i + 1 : i + 2] == "\\":
        return src.find("'", i + 3) + 1

    if src[i + 2 : i + 3] == "'":
        return i + 3

    m = WORD.match(src, i + 1)
    return m.end() if m else i + 1


def skip(toks: list, i: int) -> int:
    """The index past the item at `i`: past the `}` closing its first `{`, else past its `;`; or
    at the bracket that closes the block around it."""
    depth, opened = 0, False
    while i < len(toks):
        kind, text, _ = toks[i]
        i += 1
        if kind != "p":
            continue

        if text in "([{":
            depth += 1
            opened |= text == "{" and depth == 1
        elif text in ")]}":
            depth -= 1
            if depth < 0:
                return i - 1

            if depth == 0 and opened and text == "}":
                return i
        elif text == ";" and depth == 0:
            return i

    return i


def scan(toks: list, path: str, msgs: dict[str, Msg]):
    """Adds the strings of `t!` and `tn!` in `toks` to `msgs`, with their comments."""
    notes, note, end = {}, [], 0
    for kind, text, line in toks:
        if kind == "//" and text.startswith(TAG):
            note, end = [text], line
        elif kind == "//" and note and line == end + 1:
            del notes[end + 1]
            note, end = note + [text], line
        else:
            continue

        notes[end + 1] = note

    toks = [t for t in toks if t[0] != "//"]
    texts = [t[1] for t in toks]
    i = 0
    while i < len(toks):
        kind, text, line = toks[i]
        test = ["#", "[", "cfg", "(", "test"], ["#", "[", "cfg", "(", "all", "(", "test"]
        if kind == "p" and (texts[i : i + 5] == test[0] or texts[i : i + 7] == test[1]):
            i = skip(toks, i + 1)
            continue

        if kind != "word" or text not in ("t", "tn") or texts[i + 1 : i + 3] != ["!", "("]:
            i += 1
            continue

        args = toks[i + 3 : i + 6]
        kinds = [a[0] for a in args]
        plural = args[2][1] if kinds == ["str", "p", "str"] and args[1][1] == "," else None
        if kinds[:1] == ["str"] and (text == "t" or plural is not None):
            at = args[0][2]
            add(msgs, args[0][1], plural, notes.pop(at, []), f"{path}:{at}")

        i += 3


def add(msgs: dict[str, Msg], key: str, plural: str | None, comments: list[str], at: str):
    m = msgs.get(key)
    if m is None:
        msgs[key] = Msg(plural, list(comments), at)
        return

    if plural and m.plural and plural != m.plural:
        sys.exit(f"{at}: {quote(key)} has the plural {quote(plural)}, {m.at} {quote(m.plural)}")

    m.plural = m.plural or plural
    m.comments += [c for c in comments if c not in m.comments]


def extract(paths: list[Path]) -> dict[str, Msg]:
    """The strings of `t!` and `tn!` in the Rust files `paths`, by their English key."""
    msgs = {}
    for path in paths:
        try:
            scan(list(tokens(path.read_text())), str(path), msgs)
        except Error as e:
            sys.exit(f"{path}:{e}")

    if "plural" in msgs:
        sys.exit(f'{msgs["plural"].at}: the string "plural" is the [plural] table\'s name')

    return msgs


# MARK: TOML

TOML_ESCAPES = {'"': '\\"', "\\": "\\\\", "\b": "\\b", "\t": "\\t", "\n": "\\n", "\f": "\\f"}
TOML_ESCAPES["\r"] = "\\r"


def quote(s: str) -> str:
    """`s` as a TOML basic string."""
    esc = lambda c: TOML_ESCAPES.get(c) or (f"\\u{ord(c):04X}" if c < " " or c == "\x7f" else c)
    return '"' + "".join(map(esc, s)) + '"'


def entry(lang: str, v: str | list[str]) -> str:
    if isinstance(v, str):
        return f"{lang} = {quote(v)}"

    line = f"{lang} = [{', '.join(map(quote, v))}]"
    if len(line) <= WIDTH:
        return line

    return "\n".join([f"{lang} = [", *(f"  {quote(s)}," for s in v), "]"])


def order(key: str) -> tuple[str, str]:
    return key.casefold(), key


def text_or_forms(v) -> bool:
    return isinstance(v, str) or isinstance(v, list) and all(isinstance(s, str) for s in v)


def load(path: Path) -> tuple[str, list[str], dict, dict]:
    """The file's text, its comment lines atop, `[plural]` and the strings' tables."""
    text = path.read_text() if path.exists() else ""
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as e:
        sys.exit(f"{path}: {e}")

    lines = text.splitlines() + [""]
    top = next(i for i, l in enumerate(lines) if not l.startswith("#"))
    header = lines[:top] if lines[top] == "" else []
    plural = data.pop("plural", {})
    bad = [f"[plural] {k}" for k, v in plural.items() if not isinstance(v, str)]
    for key, table in data.items():
        if not isinstance(table, dict):
            bad.append(f"{quote(key)} is not a table")
            continue

        bad += [f"{quote(key)} {lang}" for lang, v in table.items() if not text_or_forms(v)]

    if bad:
        sys.exit(f"{path}: not a string or an array of strings: {', '.join(bad)}")

    return text, header, plural, data


def render(header: list[str], plural: dict, msgs: dict[str, Msg], values: dict) -> str:
    """The file: `header`, `[plural]`, then a table per string of `msgs`, sorted, its languages in
    `[plural]`'s order (those not in it after them)."""
    out = [*header, ""] if header else []
    out += ["[plural]", *(entry(lang, f) for lang, f in plural.items())]
    for key in sorted(msgs, key=order):
        have = values.get(key, {})
        langs = [*plural, *(lang for lang in have if lang not in plural)]
        out += ["", *(f"# {c}".rstrip() for c in msgs[key].comments), f"[{quote(key)}]"]
        out += [entry(lang, have[lang]) for lang in langs if lang in have]

    return "\n".join(out) + "\n"


# MARK: Checks

FORMULA = re.compile(r"\s*(\d+|n|\|\||&&|[=!<>]=|[-+*/%<>!?:()])")
LEVELS = (("||",), ("&&",), ("==", "!="), ("<=", ">=", "<", ">"), ("+", "-"), ("*", "/", "%"))
OPS = {
    "||": lambda a, b: int(bool(a or b)),
    "&&": lambda a, b: int(bool(a and b)),
    "==": lambda a, b: int(a == b),
    "!=": lambda a, b: int(a != b),
    "<=": lambda a, b: int(a <= b),
    ">=": lambda a, b: int(a >= b),
    "<": lambda a, b: int(a < b),
    ">": lambda a, b: int(a > b),
    "+": lambda a, b: a + b,
    "-": lambda a, b: a - b,
    "*": lambda a, b: a * b,
    "/": lambda a, b: int(a / b) if b else 0,
    "%": lambda a, b: a - b * int(a / b) if b else 0,
}


def form(formula: str, n: int) -> int:
    """The form C's `formula` picks for `n`, as nimbo evaluates it; ValueError if it doesn't read."""
    toks, at = [], 0
    while m := FORMULA.match(formula, at):
        toks.append(m[1])
        at = m.end()

    if formula[at:].strip():
        raise ValueError(f"can't read {formula[at:].strip()!r}")

    toks.append("")
    pos = 0

    def eat(t: str) -> bool:
        nonlocal pos
        if toks[pos] != t:
            return False

        pos += 1
        return True

    def ternary() -> int:
        cond = binary(0)
        if not eat("?"):
            return cond

        yes = ternary()
        if not eat(":"):
            raise ValueError("a ? without its :")

        no = ternary()
        return yes if cond else no

    def binary(level: int) -> int:
        if level == len(LEVELS):
            return unary()

        a = binary(level + 1)
        while toks[pos] in LEVELS[level]:
            op = toks[pos]
            eat(op)
            a = OPS[op](a, binary(level + 1))

        return a

    def unary() -> int:
        nonlocal pos
        if eat("!"):
            return int(not unary())

        if eat("("):
            v = ternary()
            if not eat(")"):
                raise ValueError("a ( without its )")

            return v

        t = toks[pos]
        if t != "n" and not t.isdigit():
            raise ValueError(f"a number or n, not {t or 'the end'!r}")

        pos += 1
        return n if t == "n" else int(t)

    v = ternary()
    if toks[pos]:
        raise ValueError(f"{toks[pos]!r} after the formula")

    return v


def placeholders(s: str) -> set[str] | None:
    """The `{names}` of `s`; None when a `{` or `}` is unbalanced."""
    names, i = set(), 0
    while i < len(s):
        if s.startswith(("{{", "}}"), i):
            i += 2
        elif s[i] == "}":
            return None
        elif s[i] == "{":
            end = s.find("}", i)
            if end < 0 or "{" in s[i + 1 : end]:
                return None

            names.add(s[i + 1 : end])
            i = end + 1
        else:
            i += 1

    return names


def shown(names: set[str]) -> str:
    return ", ".join(f"{{{x}}}" for x in sorted(names)) or "none"


def check(plural: dict, msgs: dict[str, Msg], values: dict) -> list[str]:
    """What is wrong with the file's translations of `msgs`."""
    out, strict = [], {}
    for lang, f in plural.items():
        try:
            counts = Counter(form(f, n) for n in range(1001))
        except ValueError as e:
            out.append(f"[plural] {lang}: {e}")
            continue

        if min(counts) < 0:
            out.append(f"[plural] {lang}: a negative form")
            continue

        strict[lang] = [counts[j] >= OFTEN for j in range(max(counts) + 1)]

    for key in sorted(msgs, key=order):
        m, have, name = msgs[key], values.get(key, {}), quote(key)
        english = placeholders(m.plural or key)
        if english is None or placeholders(key) is None:
            out.append(f"{name}: the English has an unbalanced {{ or }} ({m.at})")
            continue

        missing = [lang for lang in plural if lang not in have]
        if missing:
            out.append(f"{name}: no {', '.join(missing)}")

        out += [f"{name}: {lang} is not in [plural]" for lang in have if lang not in plural]
        for lang, rules in strict.items():
            v = have.get(lang)
            if v is None:
                continue

            if m.plural is None and not isinstance(v, str):
                out.append(f"{name}: {lang} is an array, not t!'s string")
                continue

            if m.plural is not None and (isinstance(v, str) or len(v) != len(rules)):
                count = "a string" if isinstance(v, str) else f"{len(v)} forms"
                out.append(f"{name}: {lang} has {count}, not its formula's {len(rules)} forms")
                continue

            forms = [v] if isinstance(v, str) else v
            for j, (s, keeps) in enumerate(zip(forms, rules if m.plural else [True])):
                got, where = placeholders(s), f"{lang}[{j}]" if m.plural else lang
                if s == "":
                    out.append(f"{name}: {where} is empty")
                elif got is None:
                    out.append(f"{name}: {where} has an unbalanced {{ or }}: {quote(s)}")
                elif (got != english) if keeps else not (got <= english):
                    out.append(f"{name}: {where} has {shown(got)}, the English {shown(english)}")

    return out


# MARK: Main


def main():
    p = argparse.ArgumentParser(description="The strings of t! and tn! in one TOML file.")
    p.add_argument("--check", action="store_true", help="check only, the file as it is")
    p.add_argument("file", type=Path, help="the TOML file, locales.toml")
    p.add_argument("src", type=Path, nargs="+", help="a Rust file, or a folder of them")
    a = p.parse_args()

    paths = sorted({x for s in a.src for x in ([s] if s.is_file() else s.rglob("*.rs"))})
    msgs = extract(paths)
    text, header, plural, values = load(a.file)
    added = [k for k in sorted(msgs, key=order) if k not in values]
    removed = [k for k in sorted(values, key=order) if k not in msgs]
    canon = render(header, plural, msgs, values)
    problems = []
    if a.check:
        problems += [f"{quote(k)}: not in the file, but in the code" for k in added]
        problems += [f"{quote(k)}: in the file, but not in the code" for k in removed]
        if not added and not removed and canon != text:
            problems.append("not as the rewrite writes it (order, quotes, comments)")
    else:
        if canon != text:
            a.file.write_text(canon)

        for k in added:
            print(f"added {quote(k)}")

        for k in removed:
            print(f"removed {quote(k)}")

    problems += check(plural, msgs, values)
    sys.stdout.flush()
    for x in problems:
        print(f"{a.file}: {x}", file=sys.stderr)

    if problems:
        sys.exit(1)


if __name__ == "__main__":
    main()
