#!/usr/bin/env python3
"""Read-only source proxy: python3 tools/state_dependencies.py [--edges].

Walk src/lib.rs (including new worktree modules), not main, bin, maintenance
programs or disconnected sources. Production excludes #[test], #[cfg(test)]
and positive feature gates; retain negative gates and all platform variants.
Tests include library test modules/items and tests/**/*.rs. This recognizes
this tree's simple attributes and module layout, not arbitrary Rust cfg/macros.

Edges point to the file owning an explicit import or qualified path's target,
following named imports/reexports. A glob points to its module. Inline modules
share their file. No type inference, method/trait resolution, macro expansion,
or implicit glob uses. Report mod declarations separately as a sensitivity
check: containment alone need not imply a code dependency. Self edges omitted.
Writers are literal KV method call sites, not runtime writes, inferred owners,
dynamic table names, wrapper callers or SQL. No receiver type checking.
"""
import argparse
import io
import posixpath
import re
import subprocess
import tarfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TABLES = ('submissions', 'pending_submissions', 'hub_deliveries', 'check_attempts',
          'proof_attempts', 'hub_attempts', 'failed_checks')
TOKEN = re.compile(r'''//[^\n]*|/\*.*?\*/|b?r(\#*)".*?"\1|b?"(?:\\.|[^"\\])*"|b?'(?:\\.|[^'\\])'|\w+|::|\S''', re.S)


def sources(ref):
    if ref == 'worktree':
        return {p.relative_to(ROOT).as_posix(): p.read_text(encoding='utf8')
                for base in ('src', 'tests') for p in (ROOT / base).rglob('*.rs')
                if not p.is_symlink()}
    data = subprocess.check_output(['git', 'archive', ref, 'src', 'tests'], cwd=ROOT)
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        return {f.name: archive.extractfile(f).read().decode()
                for f in archive if f.isfile() and f.name.endswith('.rs')}


def delimiters(tokens):
    stack, ends = [], {}
    for i, t in enumerate(tokens):
        if t in ('(', '[', '{'):
            stack.append(i)
        elif t in (')', ']', '}'):
            ends[stack.pop()] = i
    if stack:
        raise ValueError('unbalanced source tokens')
    return ends


def item_end(t, ends, start):
    # Attribute target: item/block, statement, or field. Skip argument lists.
    i = start
    while i < len(t):
        if t[i] in (';', ','):
            return i + 1
        if t[i] == '{':
            return ends[i] + 1
        if t[i] == '}':
            return i
        i = ends.get(i, i) + 1
    return i


def scan(text, test_file):
    t, lines = [], []
    line = 1
    last = 0
    for match in TOKEN.finditer(text):
        line += text.count('\n', last, match.start())
        last = match.start()
        if not match[0].startswith(('//', '/*')):
            t.append(match[0])
            lines.append(line)
    ends = delimiters(t)
    kind = ['test' if test_file else 'prod'] * len(t)
    paths = {}
    for i, token in enumerate(t):
        if token != '#' or t[i+1:i+2] != ['['] or not kind[i]:
            continue
        j = ends[i+1] + 1
        attr = ''.join(t[i+2:j-1])
        if attr.startswith('path='):
            paths[j] = attr.split('"')[1]
        if attr in ('test', 'cfg(test)') or attr.startswith('cfg(feature='):
            end = item_end(t, ends, j)
            kind[j:end] = ['test' if 'test' in attr else None] * (end-j)
        kind[i:j] = [None] * (j-i)
    return t, lines, kind, paths, ends


def imports(tokens, prefix=()):
    """Expand nested use trees into (path, local name) pairs."""
    path = prefix
    it = iter(tokens)
    for token in it:
        if token == '{':
            yield from imports(it, path)
        elif token in (',', '}'):
            path = prefix
            if token == '}':
                return
        elif token == '::':
            continue
        else:
            if token != 'self' or not path:
                path += (token,)
            sep = next(it, ';')
            if sep == '::':
                continue
            yield path, next(it) if sep == 'as' else path[-1]
            path = prefix
            if sep == '}':
                return


def references(t):
    i = 0
    while i < len(t):
        if t[i] == 'use':
            j = t.index(';', i)
            yield from imports(t[i+1:j])
            i = j + 1
        elif t[i].isidentifier() and t[i+1:i+2] == ['::']:
            j = i + 1
            while j+1 < len(t) and t[j] == '::' and t[j+1].isidentifier():
                j += 2
            yield tuple(t[i:j:2]), None
            i = j
        else:
            i += 1


def graph_for(files):
    owners, aliases, refs = {}, {}, {}
    declarations = set()
    sites = {table: {'prod': [], 'test': []} for table in TABLES}
    seen = set()

    def visit(file, module, testing):
        if file in seen:
            return
        seen.add(file)
        t, lines, kind, paths, ends = scan(files[file], testing)
        if not testing:
            owners[module] = file
            refs[module] = list(references([v for v, k in zip(t, kind) if k == 'prod']))
            for path, name in refs[module]:
                if name and name != '*':
                    aliases[module + (name,)] = (module, path)
        for i, token in enumerate(t):
            if not kind[i]:
                continue
            if token == 'mod' and t[i+2] == ';' and file.startswith('src/'):
                name = t[i+1]
                child = module + (name,)
                if i in paths:
                    target = posixpath.normpath(posixpath.join(posixpath.dirname(file), paths[i]))
                else:
                    base = posixpath.dirname(file) if file.endswith(('/lib.rs', '/mod.rs')) else file[:-3]
                    stem = base + '/' + name
                    target = stem + '.rs' if stem + '.rs' in files else stem + '/mod.rs'
                if kind[i] == 'prod':
                    declarations.add((file, target))
                visit(target, child, kind[i] == 'test')
            if token not in ('insert', 'put', 'delete') or t[i-1] != '.' or t[i+1] != '(':
                continue
            table = t[i+2][1:-1]
            if table not in sites or t[i+2] != '"' + table + '"':
                continue
            # KV insert takes 3 arguments; exclude two-argument map inserts.
            j = i + 2
            args = 1
            while j < ends[i+1]:
                if t[j] == ',' and j+1 < ends[i+1]:
                    args += 1
                j = ends.get(j, j) + 1
            if args == (2 if token == 'delete' else 3):
                sites[table][kind[i]].append(f'{file}:{lines[i]}:{token}')

    visit('src/lib.rs', (), False)
    for file in sorted(files):
        if file.startswith('tests/') and file not in seen:
            # Standalone integration tests are not lib module roots.
            t = files[file]
            if any(f'"{table}"' in t for table in TABLES):
                visit(file, (), True)

    def resolve(module, path, trail=(), first=True):
        head, *rest = path
        if head == 'crate':
            module = ()
        elif head == 'super':
            module = module[:-1]
        elif head != 'self':
            key = module + (head,)
            if key in owners:
                module = key
            elif key in aliases and key not in trail:
                base, target = aliases[key]
                return resolve(base, target + tuple(rest), trail + (key,))
            elif first:
                return None  # unrecognized leading name (e.g. external crate)
            else:
                return owners[module]  # item in the explicitly named module
        return resolve(module, rest, trail, False) if rest else owners[module]

    graph = {file: set() for file in owners.values()}
    for module, paths in refs.items():
        for original, _ in paths:
            target = resolve(module, original)
            if target and target != owners[module]:
                graph[owners[module]].add(target)
    return graph, declarations, sites


def components(graph):
    # Kosaraju: reverse finishing order, then flood the transpose.
    reverse = {v: set() for v in graph}
    for v, neighbors in graph.items():
        for w in neighbors:
            reverse[w].add(v)
    seen, order = set(), []

    def visit(g, v, group):
        if v not in seen:
            seen.add(v)
            for w in g[v]:
                visit(g, w, group)
            group.append(v)

    for v in graph:
        visit(graph, v, order)
    seen.clear()
    groups = []
    for v in reversed(order):
        group = []
        visit(reverse, v, group)
        if group:
            groups.append(sorted(group))
    return sorted(groups, key=lambda g: (-len(g), g))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--edges', action='store_true', help='also list explicit edges')
    args = parser.parse_args()
    for ref in ('14a6bc0', '976d202', 'worktree'):
        graph, declarations, sites = graph_for(sources(ref))
        print(f'\n{ref}: {len(graph)} production library files')
        if args.edges:
            for src in sorted(graph):
                print(src, '->', *sorted(graph[src]))
        for label in ('explicit', 'including mod declarations'):
            if label != 'explicit':
                for src, dst in declarations:
                    graph[src].add(dst)
            groups = components(graph)
            print(f'{label}: {sum(map(len, graph.values()))} edges, {len(groups)} SCCs, largest {len(groups[0])}')
            for group in groups:
                if len(group) > 1:
                    print(' ', len(group), *group)
        for table, kinds in sites.items():
            for kind, hits in kinds.items():
                print(table, kind, len(hits), *sorted(hits))


if __name__ == '__main__':
    main()
