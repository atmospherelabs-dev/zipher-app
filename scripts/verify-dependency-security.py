#!/usr/bin/env python3
"""Check the resolved wallet dependencies and its stdio-only MCP contract.

From rust/: cargo metadata --locked --format-version 1 > /tmp/zipher-metadata.json
Then: python3 ../scripts/verify-dependency-security.py /tmp/zipher-metadata.json
Only the Python standard library is required. This checks build inputs, not
installed binaries, and is deliberately narrower than a full advisory audit.
"""

import json
import hashlib
import re
import sys
from pathlib import Path

RSA_VERSION = "0.10.0-rc.20"

# libsqlite3-sys 0.35.0 is vendored with SQLCipher 4.20.0 (SQLite 3.54.1), which
# contains the RUSTSEC-2026-0459 fix; the audit matches only the crate version.
# Accept that one finding only for this exact reviewed source.
SQLITE_ADVISORY = "RUSTSEC-2026-0459"
SQLITE_VERSION = "0.35.0"
SQLITE_SOURCE_SHA256 = {
    # sqlcipher-src 420.0.0+sqlcipher-4.20.0-sqlite-3.54.1 (its SHA256SUMS).
    "sqlcipher/sqlite3.c": "8cd2347d18886fee4651153fabeeeffb7cec008700987dab1c00261febc4220f",
    "sqlcipher/sqlite3.h": "e36eb6ed4de77e56a633866a8f84ed339785662d0cf79cf099f420b638bf28ec",
    "sqlcipher/sqlite3ext.h": "48963abfefb41ac329ef9d706acb5eadba952a99a748285c9ded6b5e0942721b",
    # Adds SQLCipher 4.20's init/shutdown hooks, as libsqlite3-sys 0.40 does.
    "build.rs": "593fdffcb0a8adee73e234acea9c1ce15022be190c339663fa7d21478ae4cb5c",
}


def validate_sqlite_source(package, repo_root):
    """Require the vendored crate carrying the reviewed fixed SQLCipher source."""
    if package.get("version") != SQLITE_VERSION:
        return [f"Unreviewed libsqlite3-sys {package.get('version')!r}; require vendored {SQLITE_VERSION}."]
    try:
        directory = repo_root / "rust/vendor/libsqlite3-sys"
        if Path(package["manifest_path"]).resolve() != (directory / "Cargo.toml").resolve():
            return ["libsqlite3-sys must use the vendored SQLCipher 4.20 source."]
        for relative, expected in SQLITE_SOURCE_SHA256.items():
            if hashlib.sha256((directory / relative).read_bytes()).hexdigest() != expected:
                return [f"Reviewed libsqlite3-sys source changed: {relative}."]
    except (OSError, KeyError, TypeError):
        return ["Cannot verify the vendored libsqlite3-sys source."]
    return []


# RUSTSEC-2026-0620 affects curve25519-dalek 4.0.0-4.1.3 only on its AVX-512
# backend (nightly compiler plus avx512ifma/avx512vl CPU). Only 5.1.0 is fixed,
# and arti, ed25519-dalek, snow and xeddsa require ^4. Accept that one finding
# only for 4.1.3 and only while the build forces the serial backend, the
# advisory's documented workaround for these versions.
DALEK_ADVISORY = "RUSTSEC-2026-0620"
DALEK_VERSION = "4.1.3"
DALEK_SERIAL_CFG = 'curve25519_dalek_backend="serial"'


def build_rustflags(config):
    """Read [build] rustflags from a Cargo config without tomllib (CI has 3.10)."""
    lines = [line for line in config.splitlines() if not line.lstrip().startswith("#")]
    section, body = None, []
    for line in lines:
        stripped = line.strip()
        if re.fullmatch(r"\[[^\]]+\]", stripped):
            section = stripped
        elif section == "[build]":
            body.append(line)
    match = re.search(r"^\s*rustflags\s*=\s*\[(.*?)\]", "\n".join(body), re.S | re.M)
    if not match:
        raise KeyError("rustflags")
    # TOML basic strings with \" escapes are valid JSON strings.
    flags = json.loads("[" + re.sub(r",\s*$", "", match.group(1).strip()) + "]")
    if not all(isinstance(flag, str) for flag in flags):
        raise TypeError()
    return flags


def validate_dalek_backend(repo_root):
    """Require rust/.cargo/config.toml to force curve25519-dalek's serial backend."""
    try:
        flags = build_rustflags((repo_root / "rust/.cargo/config.toml").read_text())
    except (OSError, ValueError, KeyError, TypeError):
        return ["Cannot read build.rustflags from rust/.cargo/config.toml."]
    if not any(flags[i] == "--cfg" and flags[i + 1] == DALEK_SERIAL_CFG
               for i in range(len(flags) - 1)):
        return [f"curve25519-dalek must be built with --cfg {DALEK_SERIAL_CFG} ({DALEK_ADVISORY})."]
    return []


RSA_CHECKSUM ="2389407c34c6039d7c8740520ec758090883c5b92df93a5edada2779256bf2e0"


def validate_rsa_source(package, repo_root):
    """Verify the exact published source containing upstream's November fix."""
    if package.get("version") != RSA_VERSION:
        return [f"Unreviewed RSA {package.get('version')!r}; require {RSA_VERSION}."]
    try:
        directory = Path(package["manifest_path"]).parent
        checksum_file = directory / ".cargo-checksum.json"
        if checksum_file.exists():
            checksum = json.loads(checksum_file.read_text())["package"]
        else:
            # Newer Cargo versions do not create .cargo-checksum.json for
            # registry sources. Verify the actual cached registry archive.
            archive = directory.parents[2] / "cache" / directory.parent.name / f"rsa-{RSA_VERSION}.crate"
            checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
        catalog = json.loads((repo_root / "rust/vendor/reviewed-rsa.json").read_text())
        if checksum != RSA_CHECKSUM or catalog["archive_sha256"] != RSA_CHECKSUM:
            return ["RSA does not match the reviewed published archive."]
        files = catalog["source_sha256"]
        if not files or not {"Cargo.toml", "src/pkcs1v15.rs", "src/private_key.rs"}.issubset(files):
            return ["RSA source integrity catalog is incomplete."]
        actual = {str(path.relative_to(directory)) for path in directory.rglob("*.rs")} | {"Cargo.toml"}
        if actual != set(files):
            return ["RSA contains unreviewed or missing source files."]
        for relative, expected in files.items():
            path = Path(relative)
            if path.is_absolute() or ".." in path.parts:
                return ["RSA source integrity catalog contains an invalid path."]
            if hashlib.sha256((directory / path).read_bytes()).hexdigest() != expected:
                return [f"Reviewed RSA source changed: {relative}."]
    except (OSError, KeyError, ValueError, TypeError):
        return ["Cannot verify the reviewed RSA source and registry checksum."]
    return []


def validate_audit(audit, rsa_verified=False, sqlite_verified=False, dalek_serial=False):
    """Keep fresh advisory failures visible, including the stale RSA record."""
    try:
        findings = audit["vulnerabilities"]["list"]
        if not isinstance(findings, list):
            raise TypeError()
        errors = []
        for finding in findings:
            advisory = finding["advisory"]["id"]
            package = finding["package"]
            # RustSec still says patched=[] as of November 4. Source verification
            # is mandatory in validate(); never ignore every version of this CVE.
            if rsa_verified and (advisory, package["name"], package["version"]) == (
                "RUSTSEC-2023-0071", "rsa", RSA_VERSION
            ):
                continue
            if sqlite_verified and (advisory, package["name"], package["version"]) == (
                SQLITE_ADVISORY, "libsqlite3-sys", SQLITE_VERSION
            ):
                continue
            if dalek_serial and (advisory, package["name"], package["version"]) == (
                DALEK_ADVISORY, "curve25519-dalek", DALEK_VERSION
            ):
                continue
            errors.append(f"Unresolved advisory: {advisory} {package['name']} {package['version']}.")
        for kind, findings in audit.get("warnings", {}).items():
            if kind != "unmaintained" and findings:
                packages = ", ".join(
                    f"{finding.get('package', {}).get('name', 'unknown')} "
                    f"{finding.get('package', {}).get('version', 'unknown')}"
                    for finding in findings
                )
                errors.append(f"Unresolved audit warning category: {kind}: {packages}.")
        return errors
    except (KeyError, TypeError):
        return ["Audit input must contain a completed cargo-audit JSON report."]


def release_version(value):
    """Accept reviewed release versions, excluding prereleases."""
    if not isinstance(value, str):
        return None
    match = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:\+[0-9A-Za-z.-]+)?", value)
    return tuple(map(int, match.groups())) if match else None


def archive_version(lock):
    """Read only archive's package block in pub's generated lockfile format."""
    block = re.search(r"^  archive:\r?\n(.*?)(?=^  \S|^\S|\Z)", lock, re.M | re.S)
    if not block:
        return None
    versions = re.findall(r"^    version: [\"']?([^\s\"']+)[\"']?\s*$", block[1], re.M)
    return versions[0] if len(versions) == 1 else None


def validate(metadata, repo_root):
    errors = []
    try:
        nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
        packages = [package for package in metadata["packages"] if package["id"] in nodes]
    except (KeyError, TypeError):
        return ["Cargo metadata must contain the resolved dependency graph; omit --no-deps."]

    for required in ("rustls", "rmcp"):
        if not any(package.get("name") == required for package in packages):
            errors.append(f"Resolved graph is missing required {required}.")

    adapted = {"ows-signer", "ows-lib", "tor-llcrypto", "tor-key-forge", "tor-keymgr", "ssh-key"}
    resolved_adapters = [package for package in packages if package.get("name") in adapted]
    if resolved_adapters:
        try:
            vendor = repo_root / "rust/vendor"
            records = {item["name"]: item for item in json.loads((vendor / "security-adapters.json").read_text())["adapters"]}
            for package in resolved_adapters:
                name = package["name"]
                record = records[name]
                directory = vendor / name
                if (directory / "Cargo.lock").exists():
                    errors.append(f"Unexpected standalone {name} lockfile; rust/Cargo.lock is authoritative.")
                actual = {str(path.relative_to(directory)) for path in directory.rglob("*.rs")} | {"Cargo.toml"}
                if actual != set(record["source_sha256"]):
                    errors.append(f"{name} contains unreviewed or missing source files.")
                if (Path(package["manifest_path"]).resolve() != (directory / "Cargo.toml").resolve()
                        or package["version"] != record["version"]):
                    errors.append(f"{name} must use the reviewed security adapter.")
                if hashlib.sha256((vendor / record["patch"]).read_bytes()).hexdigest() != record["patch_sha256"]:
                    errors.append(f"Reviewed {name} compatibility patch changed.")
                for relative, expected in record["source_sha256"].items():
                    if hashlib.sha256((directory / relative).read_bytes()).hexdigest() != expected:
                        errors.append(f"Reviewed adapter source changed: {name}/{relative}.")
        except (OSError, KeyError, ValueError, TypeError):
            errors.append("Cannot verify the reviewed crypto compatibility adapters.")

    bounds = {
        "rustls": ((0, 23, 46), (0, 24, 0)),
        "rmcp": ((3, 9, 0), (4, 0, 0)),
        "zip": ((9, 0, 0), None),
        "crypto-bigint": ((0, 7, 10), (0, 8, 0)),
    }
    for package in packages:
        name = package.get("name")
        if name == "rsa":
            errors.extend(validate_rsa_source(package, repo_root))
        if name == "libsqlite3-sys":
            errors.extend(validate_sqlite_source(package, repo_root))
        if name not in bounds:
            continue
        raw_version = package.get("version", "")
        version = release_version(raw_version)
        floor, ceiling = bounds[name]
        if version is None or version < floor or (ceiling is not None and version >= ceiling):
            expected = ">=" + ".".join(map(str, floor))
            if ceiling is not None:
                expected += ", <" + ".".join(map(str, ceiling))
            errors.append(f"Unreviewed {name} {raw_version!r}; require release {expected}.")
        if name == "rmcp":
            features = nodes[package["id"]].get("features")
            if not isinstance(features, list) or not all(isinstance(feature, str) for feature in features):
                errors.append("Resolved rmcp feature list is missing or invalid.")
            elif any(feature == "server-side-http" or feature.startswith("transport-streamable-http-server")
                     for feature in features):
                errors.append("rmcp HTTP server transport is enabled; Zipher MCP must remain stdio-only.")

    try:
        raw_archive = archive_version((repo_root / "pubspec.lock").read_text())
    except OSError:
        raw_archive = None
    version = release_version(raw_archive) if raw_archive is not None else None
    if version is None or not (4, 5, 2) <= version < (5, 0, 0):
        errors.append(f"Unreviewed Dart archive {raw_archive!r}; require release >=4.5.2, <5.0.0.")

    for obsolete in ("Cargo.toml", "Cargo.lock"):
        if (repo_root / obsolete).exists():
            errors.append(f"Obsolete root {obsolete} is present; rust/ is the authoritative Cargo workspace.")
    return errors


def main(argv):
    if len(argv) not in (2, 3):
        sys.exit(f"Usage: {Path(argv[0]).name} cargo-metadata.json [cargo-audit.json]")
    try:
        metadata = json.loads(Path(argv[1]).read_text())
    except (OSError, ValueError) as error:
        sys.exit(f"Cannot read Cargo metadata: {error}")
    errors = validate(metadata, Path(__file__).resolve().parent.parent)
    if len(argv) == 3:
        try:
            active = {node["id"] for node in metadata["resolve"]["nodes"]}
            rsa_verified = any(
                package["name"] == "rsa" and package["id"] in active
                and not validate_rsa_source(package, Path(__file__).resolve().parent.parent)
                for package in metadata["packages"]
            )
            sqlite_verified = any(
                package["name"] == "libsqlite3-sys" and package["id"] in active
                and not validate_sqlite_source(package, Path(__file__).resolve().parent.parent)
                for package in metadata["packages"]
            )
            dalek_serial = not validate_dalek_backend(Path(__file__).resolve().parent.parent)
            audit = json.loads(Path(argv[2]).read_text())
            errors.extend(validate_audit(audit, rsa_verified=rsa_verified,
                                         sqlite_verified=sqlite_verified,
                                         dalek_serial=dalek_serial))
        except (OSError, ValueError, KeyError, TypeError) as error:
            errors.append(f"Cannot read fresh audit report: {error}")
    if errors:
        sys.exit("\n".join(errors))
    if len(argv) == 3 and audit["vulnerabilities"]["list"]:
        print("RustSec findings matched only by version were checked against reviewed source: RSA's November fix, SQLCipher 4.20 / SQLite 3.54.1 in libsqlite3-sys, and curve25519-dalek 4.1.3 forced to its serial backend.")
    print("Verified reviewed rustls/rmcp/archive versions, safe optional Rust zip, stdio-only MCP, and the authoritative rust/ workspace.")


if __name__ == "__main__":
    main(sys.argv)
