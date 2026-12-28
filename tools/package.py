#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Build the FSX Core release packages.

For each platform (Windows is cross-built with MinGW-w64) this writes a
versioned archive with the server binary, the fsx_core resource, the example
resources, the Lua annotations, the migration catalog, an example
configuration, the documentation, supervisor files, license texts, a
dependency inventory, a source pointer, MANIFEST.json and SHA256SUMS. Beside
the packages it writes the source archive of the commit, a `.sha256` per
archive and, with --sign, a minisign `.minisig` per archive.

Two builds of one commit give the same files, byte for byte, except for the
binary. `--compare A B` checks two archives for exactly that.

Usage:
  python3 tools/package.py [--platform linux-x86_64|windows-x86_64|all]
                           [--out DIR] [--allow-dirty] [--check-source]
                           [--sign SECRET_KEY_FILE [--pubkey PUBLIC_KEY_FILE]]
  python3 tools/package.py --compare ARCHIVE_A ARCHIVE_B

--check-source also builds the core from the source archive alone, offline.
The default output directory is dist/<commit>. The secret key must live
outside the repository; packaging/minisign.pub is the default public key.
"""

import argparse
import gzip
import hashlib
import io
import json
import os
import posixpath
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import zipfile
from pathlib import Path

import signing

ROOT = Path(__file__).resolve().parent.parent
PLATFORMS = {
    "linux-x86_64": {"target": "x86_64-unknown-linux-gnu", "exe": "fsx-server"},
    "windows-x86_64": {"target": "x86_64-pc-windows-gnu", "exe": "fsx-server.exe"},
}
DOCS = tuple(
    f"docs/{name}.md"
    for name in (
        "installation",
        "containers",
        "configuration",
        "operations",
        "scripting",
        "architecture",
        "storage",
        "protocol",
        "performance",
    )
)
IMAGES = ("docs/images/resource-monitor.jpg",)
# The Corresponding Source: everything needed to build and package the core,
# without the reserved brand artwork.
SOURCE_PATHS = [
    ".gitattributes",
    ".gitignore",
    "CHANGELOG.md",
    "CONTRIBUTING.md",
    "Cargo.lock",
    "Cargo.toml",
    "LICENSE.md",
    "LICENSES/",
    "README.md",
    "SECURITY.md",
    "crates/",
    "docs/",
    "packaging/",
    "resources/",
    "rust-toolchain.toml",
    "schemas/",
    "tools/",
]
MD_LINK = re.compile(r"(!?)\[([^\]\n]*)\]\(([^)\s]+)\)")
LICENSE_PREFIXES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE")


def fail(message):
    sys.stderr.write(f"package: {message}\n")
    sys.exit(2)


def run(cmd, env=None, cwd=ROOT, capture=True):
    p = subprocess.run(
        cmd, cwd=cwd, env=env, capture_output=capture, text=True, check=False
    )
    if p.returncode != 0:
        detail = (p.stderr or "")[-4000:] if capture else ""
        fail(f"{' '.join(map(str, cmd))} failed\n{detail}")
    return p.stdout if capture else ""


def git(*args):
    return run(["git", *args]).strip()


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def cargo_env(remap=False):
    """The build environment; with `remap`, plus path remapping
    for rustc and the C compiler (ring and SQLite are C), so no path of the
    build host (checkout, cargo home, target directory, toolchain) is written
    into a release binary."""
    e = dict(os.environ)
    e.setdefault("CARGO_TARGET_DIR", str(Path.home() / ".cache/fsx-target"))
    if shutil.which("x86_64-w64-mingw32-gcc"):
        e.setdefault(
            "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER", "x86_64-w64-mingw32-gcc"
        )
        e.setdefault("CC_x86_64_pc_windows_gnu", "x86_64-w64-mingw32-gcc")
    if not remap:
        return e
    cargo_home = Path(e.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    target_dir = Path(e["CARGO_TARGET_DIR"]).resolve()
    sysroot = Path(run(["rustc", "--print", "sysroot"]).strip()).resolve()
    prefixes = [
        (ROOT, "/fsx"),
        (cargo_home, "/cargo"),
        (target_dir, "/target"),
        (sysroot, "/rust"),
    ]
    flags = [f for f in e.get("CARGO_ENCODED_RUSTFLAGS", "").split("\x1f") if f]
    flags += [f"--remap-path-prefix={path}={to}" for path, to in prefixes]
    e["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    # CFLAGS are split on whitespace: a path with a space cannot be mapped.
    cflags = [f"-ffile-prefix-map={path}={to}" for path, to in prefixes if " " not in str(path)]
    for triple in (p["target"] for p in PLATFORMS.values()):
        key = f"CFLAGS_{triple.replace('-', '_')}"
        e[key] = " ".join(filter(None, [e.get(key, ""), *cflags]))
    return e


def build(target):
    """Build the release binary for `target`; returns its path."""
    env = cargo_env(remap=True)
    if target.endswith("windows-gnu"):
        # MinGW's linker stamps the build time into the PE header, and the
        # COFF symbol table names the temporary import libraries rustc
        # writes under the target directory, which no remapping reaches:
        # drop the timestamp and strip the symbols.
        env["CARGO_ENCODED_RUSTFLAGS"] += (
            "\x1f-Clink-arg=-Wl,--no-insert-timestamp\x1f-Cstrip=symbols"
        )
    out = run(
        [
            "cargo",
            "build",
            "--release",
            "--locked",
            "-p",
            "fsx-server",
            "--bin",
            "fsx-server",
            "--target",
            target,
            "--message-format=json-render-diagnostics",
        ],
        env=env,
    )
    exe = None
    for line in out.splitlines():
        msg = json.loads(line)
        if (
            msg.get("reason") == "compiler-artifact"
            and msg["target"]["name"] == "fsx-server"
            and msg.get("executable")
        ):
            exe = msg["executable"]
    if not exe:
        fail(f"no fsx-server executable for {target}")
    return Path(exe)


def version_info(binary):
    """What the Linux binary reports about itself: versions and catalog."""
    info = json.loads(run([str(binary), "version"]))
    if not info.get("ok"):
        fail(f"{binary} version failed")
    info.pop("ok")
    return info


def migration_checksum(version, name, sql):
    """The catalog checksum of crates/fsx-storage/src/migrate.rs."""
    h = hashlib.sha256()
    for part in (
        b"fsx-migration",
        str(version).encode(),
        name.encode(),
        sql.replace("\r\n", "\n").encode(),
    ):
        h.update(len(part).to_bytes(8, "big"))
        h.update(part)
    return h.hexdigest()


def catalog(info):
    """The migration files, checked against the catalog compiled into the
    binary: what ships is exactly what the core applies."""
    files = []
    for m in info["migrations"]:
        rel = f"crates/fsx-storage/migrations/{m['version']:04d}_{m['name']}.sql"
        sql = (ROOT / rel).read_bytes()
        if migration_checksum(m["version"], m["name"], sql.decode()) != m["checksum"]:
            fail(f"{rel} does not match the catalog compiled into the binary")
        files.append((rel, f"migrations/{Path(rel).name}"))
    return files


def source_files():
    """The committed files of the repository."""
    names = run(["git", "ls-files", "-z", "--cached"]).split("\0")
    return sorted(n for n in set(names) if n and (ROOT / n).is_file())


def layout(files, platform):
    """(repository path, package path) for every copied file."""
    pairs = []
    for f in files:
        if f.startswith(("resources/fsx_core/", "resources/[fsx_examples]/")):
            pairs.append((f, f))
            if f.startswith("resources/fsx_core/server/") and f.endswith(".meta.lua"):
                pairs.append((f, f"sdk/luals/{Path(f).name}"))
        elif f.startswith("LICENSES/"):
            pairs.append((f, f"licenses/{Path(f).name}"))
        elif f.startswith(f"packaging/{platform.split('-')[0]}/"):
            pairs.append((f, f"supervisor/{f[len('packaging/'):]}"))
    pairs += [
        ("LICENSE.md", "licenses/LICENSE.md"),
        ("packaging/README.md", "README.md"),
        ("packaging/fsx.example.toml", "config/fsx.example.toml"),
        ("CHANGELOG.md", "CHANGELOG.md"),
        ("SECURITY.md", "SECURITY.md"),
        ("schemas/wire/codes.json", "schemas/wire/codes.json"),
    ] + [(d, d) for d in DOCS + IMAGES]
    for src, _ in pairs:
        if not (ROOT / src).is_file():
            fail(f"{src} is missing")
    return pairs


def inventory(target):
    """Every crate compiled into or for the binary on `target`, from
    `cargo metadata`: runtime crates are linked into it, build crates run
    only while building it (build scripts and procedural macros)."""
    meta = json.loads(
        run(
            [
                "cargo",
                "metadata",
                "--format-version",
                "1",
                "--locked",
                "--filter-platform",
                target,
            ],
            env=cargo_env(),
        )
    )
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    checksums = {
        (p["name"], p["version"]): p.get("checksum") for p in lock["package"]
    }
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = next(i for i, p in packages.items() if p["name"] == "fsx-server")
    runtime, seen, stack = set(), set(), [(root, True)]
    while stack:
        pid, linked = stack.pop()
        if (pid, linked) in seen:
            continue
        seen.add((pid, linked))
        proc_macro = any(
            "proc-macro" in t["kind"] for t in packages[pid]["targets"]
        )
        if linked and not proc_macro:
            runtime.add(pid)
        for dep in nodes[pid]["deps"]:
            kinds = [k["kind"] for k in dep["dep_kinds"]]
            if None in kinds:
                stack.append((dep["pkg"], linked and not proc_macro))
            if "build" in kinds:
                stack.append((dep["pkg"], False))
    crates = []
    for pid in {p for p, _ in seen}:
        p = packages[pid]
        workspace = p.get("source") is None
        crate_dir = Path(p["manifest_path"]).parent
        texts = (
            []
            if workspace
            else sorted(
                f.name
                for f in crate_dir.iterdir()
                if f.is_file() and f.name.upper().startswith(LICENSE_PREFIXES)
            )
        )
        crates.append(
            {
                "name": p["name"],
                "version": p["version"],
                "license": p.get("license"),
                "use": "runtime" if pid in runtime else "build",
                "source": "FSX Corresponding Source (SOURCE.md)"
                if workspace
                else "crates.io",
                "checksum": None if workspace else checksums.get((p["name"], p["version"])),
                "repository": p.get("repository"),
                "licenseFiles": [
                    f"licenses/third-party/{p['name']}-{p['version']}/{t}" for t in texts
                ],
                "_dir": str(crate_dir),
                "_texts": texts,
            }
        )
    crates.sort(key=lambda c: (c["name"], c["version"]))
    return crates


def dependency_markdown(crates, platform):
    lines = [
        f"# Dependency inventory · {platform}",
        "",
        "Generated by `tools/package.py` from `cargo metadata` for this platform. "
        "**runtime** crates are linked into `bin/`; **build** crates run only while it is built. "
        "Each crate keeps its own license; its license files, as published in the crate, are in "
        "`licenses/third-party/`. A crate marked **none published** ships without a license file.",
        "",
        "| Crate | Version | License | Use | License files |",
        "|---|---|---|---|---|",
    ]
    for c in crates:
        files = ", ".join(f"`{Path(f).name}`" for f in c["licenseFiles"])
        if not files:
            files = "LICENSES/ (FSX)" if c["checksum"] is None else "**none published**"
        lines.append(
            f"| {c['name']} | {c['version']} | {c['license']} | {c['use']} | {files} |"
        )
    return "\n".join(lines) + "\n"


def copyright_line():
    """LICENSE.md's copyright notice, which every package repeats."""
    text = (ROOT / "LICENSE.md").read_text(encoding="utf-8")
    found = re.search(r"^Copyright [0-9].*$", text, re.MULTILINE)
    if not found:
        fail("LICENSE.md names no copyright holder")
    return found.group(0)


def notice(meta):
    return f"""# Notices

FSX {meta['version']} for {meta['platform']}, built from commit `{meta['commit']}`.

{copyright_line()}

Each component carries its own terms (`licenses/LICENSE.md`). The license texts govern.

| Component | In this package | Terms |
|---|---|---|
| FSX Core server | `bin/` | GPL-3.0-only, `licenses/GPL-3.0-only.txt`. Statically links the runtime crates of `licenses/DEPENDENCIES.md`, each under its own license (`licenses/third-party/`). |
| FiveM runtime adapter | `resources/fsx_core/` except `server/sdk.lua`, `client/sdk.lua`, `client/lib.lua`, `shared/lib.lua` and `server/*.meta.lua` | GPL-3.0-only |
| Lua SDK and LuaLS annotations | `resources/fsx_core/server/sdk.lua`, `resources/fsx_core/client/sdk.lua`, `resources/fsx_core/client/lib.lua`, `resources/fsx_core/shared/lib.lua`, `resources/fsx_core/server/*.meta.lua`, `sdk/luals/` | Apache-2.0, `licenses/Apache-2.0.txt` |
| Example resources | `resources/[fsx_examples]/` | Apache-2.0 |
| Example configuration and supervisor examples | `config/`, `supervisor/` | Apache-2.0 |
| Documentation | `README.md`, `docs/`, the Markdown in `supervisor/` | CC-BY-4.0, `licenses/CC-BY-4.0.txt` |

FSX Core is distributed WITHOUT ANY WARRANTY, to the extent permitted by applicable law; see sections 15 and 16 of the GNU GPL version 3. The Corresponding Source of the binary is described in `SOURCE.md`.

The FSX logos, wordmark and other brand artwork are reserved and are not part of this package. No permission to use the FSX marks is granted.

Third-party crates that bundle other code carry its notices in their own license files, for example SQLite in `libsqlite3-sys` and the BoringSSL-derived code in `ring`.
"""


def source_markdown(meta):
    src = meta["source"]
    signed = meta["signature"]["signed"]
    archive = (
        f"It is distributed as `{src['archive']}`, SHA-256 `{src['sha256']}`, beside this package"
        + (f", signed in `{src['archive']}.minisig` by minisign key `{meta['signature']['keyId']}`." if signed else ".")
        if src.get("archive")
        else "**This build has no source archive**: it was built from an uncommitted tree, so it must not be distributed. A release always carries one."
    )
    return f"""# Corresponding Source

The binary in `bin/` is FSX Core, licensed GPL-3.0-only. Its Corresponding Source is
commit `{meta['commit']}` of the FSX core repository. {archive} The archive
needs no access to the development repository. It holds the Rust workspace, `Cargo.lock`, the
pinned toolchain, the fsx_core resource and the build and packaging scripts.

Each third-party crate is the crates.io release named in `licenses/DEPENDENCIES.json` and pinned
by checksum in `Cargo.lock`. `cargo fetch --locked` or `cargo vendor --locked` in the extracted
source retrieves them all.

## Rebuild

With rustup installed (it reads the toolchain from `rust-toolchain.toml`):

```sh
tar -xzf fsx-{meta['version']}-source.tar.gz
cd fsx-{meta['version']}-source
cargo build --release --locked -p fsx-server --target x86_64-unknown-linux-gnu
# Windows, cross-built with MinGW-w64:
cargo build --release --locked -p fsx-server --target x86_64-pc-windows-gnu
```

This package's binary was built with `{meta['buildCommand']}` and `{meta['toolchain']}`, with
`--remap-path-prefix` and `-ffile-prefix-map` mapping the checkout to `/fsx`, `CARGO_HOME` to `/cargo`,
the target directory to `/target` and the toolchain to `/rust`, so no build-host path is embedded. In a git checkout of the same commit, `python3 tools/package.py`
rebuilds the whole package.
"""


def relink(src, rel, text, shipped):
    """`text` of Markdown file `src`, placed at `rel`, with every relative
    link pointing at the packaged copy of its target. A target the package
    does not ship becomes plain text, so no link in a package is broken."""

    def fix(m):
        bang, label, target = m.groups()
        if re.match(r"^[a-z][a-z0-9+.-]*:", target) or target.startswith("#"):
            return m.group(0)
        path, _, anchor = target.partition("#")
        resolved = posixpath.normpath(posixpath.join(posixpath.dirname(src), path))
        if resolved not in shipped:
            return label
        new = posixpath.relpath(shipped[resolved], posixpath.dirname(rel) or ".")
        return f"{bang}[{label}]({new}{'#' + anchor if anchor else ''})"

    return MD_LINK.sub(fix, text)


def stage(dest, platform, binary, info, meta, files):
    """Lay out one package in `dest`."""
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    pairs = layout(files, platform) + catalog(info)
    written = {}

    def put(rel, data):
        if rel in written:
            fail(f"{rel} is written twice")
        path = dest / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        written[rel] = data

    shipped = dict(pairs)
    for src, rel in pairs:
        data = (ROOT / src).read_bytes()
        # Third-party license files ship verbatim; FSX's own Markdown,
        # licenses/LICENSE.md included, links to the packaged copies.
        if rel.endswith(".md") and not rel.startswith("licenses/third-party/"):
            data = relink(src, rel, data.decode("utf-8"), shipped).encode("utf-8")
        put(rel, data)
    put(f"bin/{PLATFORMS[platform]['exe']}", binary.read_bytes())
    put(
        "migrations/catalog.json",
        (json.dumps({"head": info["schemaHead"], "migrations": info["migrations"]}, indent=2) + "\n").encode(),
    )
    crates = inventory(PLATFORMS[platform]["target"])
    for c in crates:
        for t in c.pop("_texts"):
            put(
                f"licenses/third-party/{c['name']}-{c['version']}/{t}",
                (Path(c["_dir"]) / t).read_bytes(),
            )
        c.pop("_dir")
    put("licenses/DEPENDENCIES.json", (json.dumps(crates, indent=2) + "\n").encode())
    put("licenses/DEPENDENCIES.md", dependency_markdown(crates, platform).encode())
    put("NOTICE.md", notice(meta).encode())
    put("SOURCE.md", source_markdown(meta).encode())
    binaries = {f"bin/{PLATFORMS[platform]['exe']}"}
    manifest = dict(meta)
    manifest["files"] = [
        {"path": rel, "kind": "binary"}
        if rel in binaries
        else {"path": rel, "size": len(data), "sha256": sha256(data)}
        for rel, data in sorted(written.items())
    ]
    manifest["checksums"] = "SHA256SUMS lists every file, binaries included"
    put("MANIFEST.json", (json.dumps(manifest, indent=2) + "\n").encode())
    sums = "".join(f"{sha256(data)}  {rel}\n" for rel, data in sorted(written.items()))
    put("SHA256SUMS", sums.encode())
    for rel in binaries:
        (dest / rel).chmod(0o755)
    return written


def mode_of(rel):
    return 0o755 if rel.startswith("bin/") else 0o644


def archive(stage_dir, written, out, mtime):
    """A deterministic archive of the staged package: sorted entries, fixed
    times and owners. tar.gz for Linux, zip for Windows."""
    top = stage_dir.name
    dirs = sorted({str(Path(r).parent) for r in written} - {"."})
    dirs = sorted({str(p) for d in dirs for p in [Path(d), *Path(d).parents]} - {"."})
    if out.suffix == ".zip":
        buf = io.BytesIO()
        stamp = max(mtime, 315532800)  # zip cannot hold times before 1980
        date = tuple(time.gmtime(stamp)[:6])
        with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
            for rel in sorted(written):
                info = zipfile.ZipInfo(f"{top}/{rel}", date_time=date)
                info.compress_type = zipfile.ZIP_DEFLATED
                info.create_system = 3
                info.external_attr = (0o100000 | mode_of(rel)) << 16
                z.writestr(info, written[rel])
        out.write_bytes(buf.getvalue())
        return
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for name, data in [(d, None) for d in [""] + dirs] + sorted(written.items()):
            info = tarfile.TarInfo(f"{top}/{name}".rstrip("/"))
            info.mtime, info.uid, info.gid, info.uname, info.gname = mtime, 0, 0, "", ""
            if data is None:
                info.type, info.mode = tarfile.DIRTYPE, 0o755
                tar.addfile(info)
            else:
                info.size, info.mode = len(data), mode_of(name)
                tar.addfile(info, io.BytesIO(data))
    gz = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=gz, mtime=0) as f:
        f.write(raw.getvalue())
    out.write_bytes(gz.getvalue())


def source_archive(commit, version, out, mtime):
    """The Corresponding Source of `commit`: SOURCE_PATHS from `git archive`,
    plus SOURCE-COMMIT, normalized like the packages."""
    top = f"fsx-{version}-source"
    raw = subprocess.run(
        ["git", "archive", "--format=tar", commit, "--", *SOURCE_PATHS],
        cwd=ROOT,
        capture_output=True,
        check=True,
    ).stdout
    members = {}
    with tarfile.open(fileobj=io.BytesIO(raw)) as src:
        for m in src.getmembers():
            if m.isfile():
                members[m.name] = (src.extractfile(m).read(), m.mode & 0o777)
    members["SOURCE-COMMIT"] = (f"{commit}\n".encode(), 0o644)
    written = {name: data for name, (data, _) in members.items()}
    archive(Path(top), written, out, mtime)


def write_sum(path):
    digest = sha256(path.read_bytes())
    Path(f"{path}.sha256").write_text(f"{digest}  {path.name}\n", encoding="utf-8")
    return digest


def members(path):
    """{path inside the package: bytes} of an archive."""
    out = {}
    if path.suffix == ".zip":
        with zipfile.ZipFile(path) as z:
            for n in z.namelist():
                out[n.split("/", 1)[1]] = z.read(n)
    else:
        with tarfile.open(path) as t:
            for m in t.getmembers():
                if m.isfile():
                    out[m.name.split("/", 1)[1]] = t.extractfile(m).read()
    return out


def compare(a, b):
    """Same file list and bytes for every file but the binaries; the
    checksum lists may differ only in binary lines."""
    left, right = members(Path(a)), members(Path(b))
    problems = []
    if sorted(left) != sorted(right):
        problems.append(
            f"file lists differ: only in A {sorted(set(left) - set(right))}, only in B {sorted(set(right) - set(left))}"
        )
    binary_same = True
    for rel in sorted(set(left) & set(right)):
        if rel.startswith("bin/"):
            binary_same &= left[rel] == right[rel]
            continue
        if rel == "SHA256SUMS":
            keep = lambda d: [l for l in d.decode().splitlines() if not l.split("  ", 1)[1].startswith("bin/")]
            if keep(left[rel]) != keep(right[rel]):
                problems.append("SHA256SUMS differs outside its binary lines")
            continue
        if left[rel] != right[rel]:
            problems.append(f"{rel} differs")
    print(
        json.dumps(
            {"files": len(left), "nonBinaryIdentical": not problems, "binaryIdentical": binary_same, "problems": problems},
            indent=2,
        )
    )
    return 0 if not problems else 1


def metadata(platform, info, commit, dirty):
    version = json.loads(
        run(["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked"], env=cargo_env())
    )["packages"]
    version = next(p["version"] for p in version if p["name"] == "fsx-server")
    target = PLATFORMS[platform]["target"]
    return {
        "name": "fsx",
        "version": version,
        "platform": platform,
        "target": target,
        "commit": commit,
        "commitTime": int(git("show", "-s", "--format=%ct", "HEAD")),
        "dirty": dirty,
        "toolchain": run(["rustc", "--version"]).strip(),
        "buildCommand": f"cargo build --release --locked -p fsx-server --target {target}"
        + (
            ", rustflags -Clink-arg=-Wl,--no-insert-timestamp -Cstrip=symbols"
            if target.endswith("windows-gnu")
            else ""
        ),
        "sqlite": info["sqlite"],
        "schemaHead": info["schemaHead"],
        "configVersion": info["configVersion"],
        "wireVersions": info["wireVersions"],
        "layout": {
            "readOnly": "the whole package; install it under a release directory the service account cannot write",
            "writable": "none here: config, credentials, world data and backups live outside the package (docs/installation.md)",
        },
        "source": {},
        "signature": signing.manifest_entry(),
    }


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--platform", default="all", choices=["all", *PLATFORMS])
    ap.add_argument("--out", type=Path)
    ap.add_argument("--allow-dirty", action="store_true")
    ap.add_argument("--check-source", action="store_true")
    ap.add_argument("--compare", nargs=2, metavar="ARCHIVE")
    ap.add_argument("--sign", type=Path, metavar="SECRET_KEY_FILE")
    ap.add_argument("--pubkey", type=Path, metavar="PUBLIC_KEY_FILE")
    args = ap.parse_args()
    if args.compare:
        return compare(*args.compare)
    commit = git("rev-parse", "HEAD")
    dirty = bool(git("status", "--porcelain", "--untracked-files=no"))
    if dirty and not args.allow_dirty:
        fail("the tree has uncommitted changes; commit them, or pass --allow-dirty for a package without Corresponding Source")
    if args.pubkey and not args.sign:
        fail("--pubkey needs --sign")
    if args.sign and dirty:
        fail("--sign needs a clean tree: a build with uncommitted changes must not be distributed")
    try:
        pub = args.pubkey or ROOT / "packaging/minisign.pub"
        key = signing.release_key(args.sign, pub, ROOT) if args.sign else None
    except signing.SigningError as e:
        fail(f"--sign: {e}")
    signable = []
    platforms = list(PLATFORMS) if args.platform == "all" else [args.platform]
    out = args.out or ROOT / "dist" / commit[:12]
    out.mkdir(parents=True, exist_ok=True)
    linux = build(PLATFORMS["linux-x86_64"]["target"])
    info = version_info(linux)
    files = source_files()
    mtime = int(git("show", "-s", "--format=%ct", "HEAD"))
    results = {}
    source = {}
    if not dirty:
        meta = metadata("linux-x86_64", info, commit, dirty)
        src = out / f"fsx-{meta['version']}-source.tar.gz"
        source_archive(commit, meta["version"], src, mtime)
        source = {"archive": src.name, "sha256": write_sum(src)}
        signable.append((src, signing.comment(src.name, meta["version"], commit, "source")))
        results["source"] = {"file": str(src), "sha256": source["sha256"], "bytes": src.stat().st_size}
    for platform in platforms:
        binary = linux if platform == "linux-x86_64" else build(PLATFORMS[platform]["target"])
        meta = metadata(platform, info, commit, dirty)
        meta["source"] = source
        name = f"fsx-{meta['version']}-{platform}"
        suffix = ".zip" if platform.startswith("windows") else ".tar.gz"
        path = out / f"{name}{suffix}"
        trusted = signing.comment(path.name, meta["version"], commit, platform)
        if key:
            meta["signature"] = signing.manifest_entry(key, path.name, trusted)
        with tempfile.TemporaryDirectory() as tmp:
            stage_dir = Path(tmp) / name
            written = stage(stage_dir, platform, binary, info, meta, files)
            archive(stage_dir, written, path, mtime)
        signable.append((path, trusted))
        results[platform] = {
            "file": str(path),
            "sha256": write_sum(path),
            "bytes": path.stat().st_size,
            "files": len(written),
            "unpackedBytes": sum(map(len, written.values())),
        }
    if key:
        try:
            sigs = signing.sign_release(signable, args.sign, key)
        except signing.SigningError as e:
            fail(str(e))
        for entry in results.values():
            entry["minisig"] = sigs[entry["file"]]
    print(json.dumps({"ok": True, "commit": commit, "dirty": dirty, "signed": bool(key), "packages": results}, indent=2))
    if args.check_source and source:
        check_source(out / source["archive"])
    return 0


def check_source(src):
    """Build the core from the extracted source archive alone, offline."""
    with tempfile.TemporaryDirectory() as tmp:
        with tarfile.open(src) as t:
            t.extractall(tmp, filter="data")
        tree = next(Path(tmp).iterdir())
        env = cargo_env()
        env["CARGO_TARGET_DIR"] = str(Path(tmp) / "target")
        run(["cargo", "build", "--locked", "--offline", "-p", "fsx-server"], env=env, cwd=tree)
        print(json.dumps({"sourceBuilds": True, "archive": src.name}))


if __name__ == "__main__":
    sys.exit(main())
