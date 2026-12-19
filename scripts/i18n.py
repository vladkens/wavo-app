# Copyright (c) vladkens | MIT License | https://github.com/vladkens/nimbo
# /// script
# requires-python = ">=3.11"
# ///
"""i18n: the strings a Rust app marks with `t!` and `tn!`, kept in one TOML file with every
language side by side (nimbo's own `locales.toml`, or an app's), then checked.

  uv run scripts/i18n.py <locales.toml> <src>...          rewrite the file from the code, check it
  uv run scripts/i18n.py --check <locales.toml> <src>...  check only, the file as it is (CI)

<src> is a Rust file, or a folder of them. The file names the language of the code's strings,
`source` (English, `en`, without it), under which the rewrite writes a comment of the plural forms
of each language; then a table per source string, `t!`'s text or `tn!`'s first form, sorted
(casefold, then as is), with a string per language for `t!` or an array of its plural forms for
`tn!`, in the order CLDR's categories have them (FORMS); a language missing from a table shows the
source string. The file's languages are those of its tables.

  source = "en"
  # A plural's forms in each language, by CLDR's categories:
  # de, en: one, other
  # ru: one, few, many

  # Translators: the comment right before the string in the code.
  ["{n} file"]
  de = ["{n} Datei", "{n} Dateien"]
  ru = ["{n} файл", "{n} файла", "{n} файлов"]

The rewrite keeps the comment lines atop the file as they are, adds an empty table for each new
string, removes those the code no longer has and prints both, and writes the rest in that order;
the comments of the tables are the code's. Then, as `--check` does, it lists what is wrong and
fails: a `tn!` with another count of forms than the source language's, a string missing a
language, a plural with another count of forms than its language's, a translation whose
`{placeholders}` aren't the source's or whose `{` or `}` is unbalanced (`{{` and `}}` are
braces); `--check` also fails on a file other than the rewrite's. A form fewer than 5 counts
under 1000 take (English's one) may leave out placeholders, as `msgfmt -c` lets it.

The strings are read by a Rust lexer: comments, doc comments and the items behind `#[cfg(test)]`
or `#[cfg(all(test, …))]` are left out (an item ends at the `}` that closes its first `{`, else
at its `;`); a `// Translators: …` comment on the lines right before a string goes with it.
"""

import argparse
import bisect
import re
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

# An array longer than this on one line goes one form per line.
WIDTH = 100
TAG = "Translators:"


class Error(Exception):
    pass


@dataclass
class Msg:
    plural: list[str] | None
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
    notes, note, end, code = {}, [], 0, 0
    for kind, text, line in toks:
        if kind != "//" or line == code:
            code = line if kind != "//" else code
            continue

        if text.startswith(TAG):
            note, end = [text], line
        elif note and line == end + 1:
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

        strs, j = [], i + 3
        while j < len(toks) and toks[j][0] == "str":
            strs.append(toks[j][1])
            if texts[j + 1 : j + 2] != [","]:
                break

            j += 2

        if strs:
            at = toks[i + 3][2]
            add(msgs, strs[0], strs if text == "tn" else None, notes.pop(at, []), f"{path}:{at}")

        i += 3


def add(msgs: dict[str, Msg], key: str, plural: list[str] | None, comments: list[str], at: str):
    m = msgs.get(key)
    if m is None:
        msgs[key] = Msg(plural, list(comments), at)
        return

    if plural and m.plural and plural != m.plural:
        listed = lambda f: ", ".join(map(quote, f))
        sys.exit(f"{at}: {quote(key)} has the forms {listed(plural)}, {m.at} {listed(m.plural)}")

    m.plural = m.plural or plural
    m.comments += [c for c in comments if c not in m.comments]


def extract(paths: list[Path]) -> dict[str, Msg]:
    """The strings of `t!` and `tn!` in the Rust files `paths`, by their key."""
    msgs = {}
    for path in paths:
        try:
            scan(list(tokens(path.read_text())), str(path), msgs)
        except Error as e:
            sys.exit(f"{path}:{e}")

    if "source" in msgs:
        sys.exit(f'{msgs["source"].at}: the string "source" is the source language\'s key')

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


def load(path: Path) -> tuple[str, list[str], str, dict]:
    """The file's text, its comment lines atop, its source language and the strings' tables."""
    text = path.read_text() if path.exists() else ""
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as e:
        sys.exit(f"{path}: {e}")

    lines = text.splitlines() + [""]
    top = next(i for i, l in enumerate(lines) if not l.startswith("#"))
    header = lines[:top] if lines[top] == "" else []
    source = data.pop("source", "en")
    bad = [] if isinstance(source, str) else ["source"]
    for key, table in data.items():
        if not isinstance(table, dict):
            bad.append(f"{quote(key)} is not a table")
            continue

        bad += [f"{quote(key)} {lang}" for lang, v in table.items() if not text_or_forms(v)]

    if bad:
        sys.exit(f"{path}: not a string or an array of strings: {', '.join(bad)}")

    return text, header, source, data


def legend(source: str, langs: list[str]) -> list[str]:
    """The comment under `source`: the categories of each language's plural forms, in order."""
    by = {}
    for lang in sorted({source, *langs}, key=order):
        by.setdefault(", ".join(c for c, _ in forms(lang)), []).append(lang)

    out = ["# A plural's forms in each language, by CLDR's categories:"]
    return out + [f"# {', '.join(tags)}: {cats}" for cats, tags in by.items()]


def render(header: list[str], source: str, msgs: dict[str, Msg], values: dict) -> str:
    """The file: `header`, `source` and its comment, then a table per string of `msgs`, sorted,
    its languages sorted."""
    langs = sorted({lang for key in msgs for lang in values.get(key, {})}, key=order)
    out = [*header, ""] if header else []
    out += [f"source = {quote(source)}", *legend(source, langs)]
    for key in sorted(msgs, key=order):
        have = values.get(key, {})
        out += ["", *(f"# {c}".rstrip() for c in msgs[key].comments), f"[{quote(key)}]"]
        out += [entry(lang, have[lang]) for lang in sorted(have, key=order)]

    return "\n".join(out) + "\n"


# MARK: Checks

# Each language's plural forms, the CLDR categories counts under 1000 take, in order; a `?` marks
# one fewer than 5 of those counts take, which may leave out placeholders. `make plurals` writes it
# (scripts/plurals.py in nimbo).
FORMS = {
    "one? other": "af ak am an as asa ast az bal bem bez bg bho bn brx ca ce cgg chr ckb csw da "
    "de doi dv ee el en eo es et eu fa ff fi fo fr fur fy gl gsw gu guw ha haw hi hu hy ia ie io "
    "it jgo jmc ka kab kaj kcg kk kkj kl kn kok kok-Latn ks ksb ku ky lb lg lij lld ln mas mg mgo "
    "ml mn mr nah nb nd ne nl nn nnh no nr nso ny nyn om or os pa pap pcm ps pt pt-PT rm rof rwk "
    "saq sc scn sd sdh seh si sn so sq ss ssy st sv sw syr ta te teo tg ti tig tk tn tr ts ug ur "
    "uz ve vec vi vo vun wa wae xh xog yi zu",
    "zero? one? two? few many other": "ar ars",
    "one few many": "be ru uk",
    "zero? one? other": "blo cv ksh lag",
    "other": "bm bo dz hnj id ig ii ja jbo jv jw kde kea km ko lkt lo ms my nqo osa sah ses sg su "
    "th to tpi und wo yo yue zh",
    "one two few other": "br dsb gv hsb sl",
    "one few other": "bs hr lt sh sr",
    "one other": "ceb fil is mk tl tzm",
    "one? few? other": "cs sk",
    "zero? one? two? few? many? other": "cy",
    "one? two? few? many? other": "ga",
    "one? two? few other": "gd",
    "one? two? other": "he iu naq sat se sma smi smj smn sms",
    "zero? one? two few many other": "kw",
    "zero one other": "lv prg",
    "one? few other": "mo ro shi",
    "one? two? few many other": "mt",
    "one? few many": "pl",
    "one two? few other": "sgs",
}
TAGS = {t: k.split() for k, tags in FORMS.items() for t in tags.split()}


def forms(lang: str) -> list[tuple[str, bool]]:
    """`lang`'s plural forms by its tag or a shorter one, each a category and whether it is rare."""
    tag = lang
    while tag not in TAGS and "-" in tag:
        tag = tag.rsplit("-", 1)[0]

    return [(c.rstrip("?"), c.endswith("?")) for c in TAGS.get(tag, ["other"])]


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


def check(source: str, msgs: dict[str, Msg], values: dict) -> list[str]:
    """What is wrong with the code's `tn!` and with the file's translations of `msgs`."""
    out = []
    langs = sorted({lang for key in msgs for lang in values.get(key, {})}, key=order)
    for key in sorted(msgs, key=order):
        m, have, name = msgs[key], values.get(key, {}), quote(key)
        src = m.plural or [key]
        got = [placeholders(s) for s in src]
        if None in got:
            out.append(f"{name}: the source has an unbalanced {{ or }} ({m.at})")
            continue

        want = set().union(*got)
        cats = forms(source)
        if m.plural and len(m.plural) != len(cats):
            names = ", ".join(c for c, _ in cats)
            out.append(f"{name}: tn! has {len(m.plural)} forms, {source} {len(cats)}: {names}")
        elif m.plural:
            for s, (_, rare), g in zip(m.plural, cats, got):
                if g != want and not rare:
                    out.append(f"{name}: tn!'s {quote(s)} has {shown(g)}, not {shown(want)}")

        missing = [lang for lang in langs if lang not in have]
        if missing:
            out.append(f"{name}: no {', '.join(missing)}")

        for lang, v in have.items():
            cats = forms(lang)
            if m.plural is None and not isinstance(v, str):
                out.append(f"{name}: {lang} is an array, not t!'s string")
                continue

            if m.plural is not None and (isinstance(v, str) or len(v) != len(cats)):
                count = "a string" if isinstance(v, str) else f"{len(v)} forms"
                names = ", ".join(c for c, _ in cats)
                out.append(f"{name}: {lang} has {count}, not its {len(cats)}: {names}")
                continue

            for j, s in enumerate([v] if isinstance(v, str) else v):
                rare = m.plural is not None and cats[j][1]
                where = f"{lang}[{j}]" if m.plural else lang
                got = placeholders(s)
                if s == "":
                    out.append(f"{name}: {where} is empty")
                elif got is None:
                    out.append(f"{name}: {where} has an unbalanced {{ or }}: {quote(s)}")
                elif not (got <= want) if rare else got != want:
                    out.append(f"{name}: {where} has {shown(got)}, the source {shown(want)}")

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
    text, header, source, values = load(a.file)
    added = [k for k in sorted(msgs, key=order) if k not in values]
    removed = [k for k in sorted(values, key=order) if k not in msgs]
    canon = render(header, source, msgs, values)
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

    problems += check(source, msgs, values)
    sys.stdout.flush()
    for x in problems:
        print(f"{a.file}: {x}", file=sys.stderr)

    if problems:
        sys.exit(1)


if __name__ == "__main__":
    main()
