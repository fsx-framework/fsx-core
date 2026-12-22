# SPDX-License-Identifier: Apache-2.0
"""minisign signatures for FSX release archives.

`tools/package.py --sign` signs each archive with the `minisign` or `rsign`
command-line tool, whichever is on PATH, minisign first. Keys are Ed25519
minisign keys and signatures are `.minisig` files. Recent versions of both
tools make another key type by default: generate the release key with -E.
"""

import base64
import shutil
import subprocess
from pathlib import Path

TOOLS = ("minisign", "rsign")
UNSIGNED = (
    "built without tools/package.py --sign: no .minisig accompanies this "
    "archive, so only its SHA-256 checksums can be checked"
)


class SigningError(Exception):
    pass


def tools():
    """[(name, path)] of the installed signing tools, minisign first."""
    return [(name, path) for name in TOOLS if (path := shutil.which(name))]


def _key_lines(path, what):
    """The decoded key of a minisign key file and its base64 line."""
    bad = SigningError(f"{path} is not a minisign {what} file")
    try:
        lines = [l.strip() for l in Path(path).read_text(encoding="utf-8").splitlines() if l.strip()]
        if len(lines) != 2 or not lines[0].startswith("untrusted comment:"):
            raise bad
        return base64.b64decode(lines[1], validate=True), lines[1]
    except ValueError:
        raise bad from None


def public_key(path):
    """The Ed25519 minisign public key in `path`: its base64 string and the
    key ID that minisign prints."""
    raw, text = _key_lines(path, "public key")
    if len(raw) != 42 or raw[:2] != b"Ed":
        raise SigningError(f"{path} is not an Ed25519 minisign public key")
    return {"publicKey": text, "keyId": f"{int.from_bytes(raw[2:10], 'little'):016X}"}


def check_secret_key(path, key):
    """Refuse a secret key that is not Ed25519 or is not the pair of `key`.
    Reads only the unencrypted header: algorithm and key ID."""
    raw, _ = _key_lines(path, "secret key")
    if len(raw) != 158 or raw[:2] != b"Ed":
        raise SigningError(f"{path} is not an Ed25519 minisign secret key")
    # Without a password (KDF "\0\0") the key ID is in clear at offset 54;
    # an encrypted key is checked by verifying its first signature.
    if raw[2:4] == b"\0\0" and f"{int.from_bytes(raw[54:62], 'little'):016X}" != key["keyId"]:
        raise SigningError(f"{path} does not belong to public key {key['keyId']}")


def comment(name, version, commit, platform):
    """The trusted comment of an archive's signature."""
    return f"file:{name} version:{version} commit:{commit} platform:{platform}"


def manifest_entry(key=None, archive=None, trusted=None):
    """MANIFEST.json's `signature`: how to verify the archive, or that it
    is unsigned."""
    if key is None:
        return {"signed": False, "reason": UNSIGNED}
    return {
        "signed": True,
        "file": f"{archive}.minisig",
        "algorithm": "Ed25519 (minisign)",
        "publicKey": key["publicKey"],
        "keyId": key["keyId"],
        "trustedComment": trusted,
        "verify": f"minisign -Vm {archive} -P {key['publicKey']}",
    }


def sign(tool, path, secret, trusted):
    """Write `<path>.minisig`. The tool reads the key's password from the
    terminal, so its input and output are the caller's."""
    name, exe = tool
    sig = Path(f"{path}.minisig")
    if name == "minisign":
        cmd = [exe, "-S", "-s", str(secret), "-x", str(sig), "-t", trusted, "-m", str(path)]
    else:
        cmd = [exe, "sign", "-s", str(secret), "-x", str(sig), "-t", trusted, str(path)]
    if subprocess.run(cmd, check=False).returncode != 0:
        raise SigningError(f"{name} could not sign {Path(path).name}")
    return sig


def trusted_comment(sig):
    lines = Path(sig).read_text(encoding="utf-8").splitlines()
    prefix = "trusted comment: "
    if len(lines) != 4 or not lines[2].startswith(prefix):
        raise SigningError(f"{sig} is not a minisign signature")
    return lines[2][len(prefix):]


def verifies(tool, path, key, sig):
    """Whether `tool` accepts `sig` for `path` under public key `key`."""
    name, exe = tool
    if name == "minisign":
        cmd = [exe, "-V", "-q", "-x", str(sig), "-P", key, "-m", str(path)]
    else:
        cmd = [exe, "verify", "-q", "-x", str(sig), "-P", key, str(path)]
    return subprocess.run(cmd, capture_output=True, check=False).returncode == 0


def check(path, key, sig, trusted, found):
    """Every installed tool verifies `sig` and its trusted comment."""
    if trusted_comment(sig) != trusted:
        raise SigningError(f"{Path(sig).name} carries another trusted comment")
    for tool in found:
        if not verifies(tool, path, key["publicKey"], sig):
            raise SigningError(f"{tool[0]} rejects {Path(sig).name} under key {key['keyId']}")


def release_key(secret, pub, root):
    """The public key in `pub` for signing with `secret`, once the secret
    key is known to be an Ed25519 key outside the repository at `root`."""
    if Path(secret).resolve().is_relative_to(root):
        raise SigningError("the secret key must live outside the repository")
    if not tools():
        raise SigningError("minisign or rsign must be on PATH")
    if not Path(pub).is_file():
        raise SigningError(f"no public key at {pub}: pass --pubkey FILE or add packaging/minisign.pub")
    try:
        key = public_key(pub)
        check_secret_key(secret, key)
    except OSError as e:
        raise SigningError(str(e)) from None
    return key


def sign_release(signable, secret, key):
    """Sign each (archive, trusted comment), then verify every signature
    with every installed tool against `key`. Returns {archive: signature}.
    On any failure it removes the archives, whose manifests name a
    signature, with their checksums and signatures."""
    found = tools()
    done = {}
    try:
        for path, trusted in signable:
            sig = sign(found[0], path, secret, trusted)
            check(path, key, sig, trusted, found)
            done[str(path)] = str(sig)
    except SigningError as e:
        for path, _ in signable:
            for f in (Path(path), Path(f"{path}.sha256"), Path(f"{path}.minisig")):
                f.unlink(missing_ok=True)
        raise SigningError(f"{e}; the archives were removed") from None
    return done
