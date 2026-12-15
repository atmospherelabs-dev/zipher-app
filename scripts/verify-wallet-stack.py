#!/usr/bin/env python3
"""Verify the active wallet graph, real NU7/NU8 protocol source, and migration-store retention.

Run against `cargo metadata --locked --format-version 1` output. This verifies
build inputs; the engine's schedule/boundary tests verify their runtime behavior.
"""
import json
import re
import sys
from pathlib import Path

metadata = json.loads(Path(sys.argv[1]).read_text())
active = {node['id'] for node in metadata['resolve']['nodes']}
packages = [p for p in metadata['packages'] if p['id'] in active]
forked = {
    'orchard', 'sapling-crypto', 'zcash_keys', 'zcash_primitives', 'zcash_proofs',
    'pasta_curves', 'reddsa', 'redjubjub', 'jubjub', 'bls12_381', 'bellman',
    'halo2_proofs', 'halo2_gadgets', 'halo2_poseidon', 'sinsemilla', 'pairing',
    'zcash_protocol', 'zcash_address', 'zcash_transparent', 'zcash_note_encryption',
    'zip321', 'zcash_script',
}
COMMON = '7.0.0-rc.1'
# Zakura crates outside the Common version line, pinned to what the zipherd
# v0.2.0 / Zakura 1.10.0 release resolves with Common 7.0.0-rc.1.
ZAKURA_EXCEPTIONS = {
    'zakura-pczt': '0.2.0-rc.1', 'zakura-zcash-script': '0.0.4-rc.1',
    'zakura-bento': '0.1.0', 'zakura-bento-core': '0.1.0', 'zakura-bento-macros': '0.1.0',
    'zakura-sensei': '0.2.0-rc.1', 'zakura-sensei-artifacts': '0.3.0-rc.1',
    'zakura-sensei-macros': '0.1.2-rc.1', 'zakura-sensei-shared': '0.3.0-rc.1',
    'zakura-udon': '0.4.0-rc.1',
}
errors = []
for package in packages:
    name = package['name']
    if name in forked:
        errors.append(f'Upstream crypto family leaked into the graph: {name}')
    expected = ZAKURA_EXCEPTIONS.get(name, COMMON)
    if name.startswith('zakura-') and package['version'] != expected:
        errors.append(f"Unexpected Zakura version: {name} {package['version']}")

expected_versions = {
    'zcash_client_backend': '0.24.0', 'zcash_client_sqlite': '0.22.0',
    'zcash_pool_migration': '0.2.0', 'zakura-pczt': '0.2.0-rc.1',
    'zakura-protocol': COMMON, 'zakura-orchard': COMMON,
    'zipher-cli': '0.3.1-rc.1', 'zipher-mcp-server': '0.3.1-rc.1',
}
for name, version in expected_versions.items():
    matches = [p for p in packages if p['name'] == name]
    if len(matches) != 1 or matches[0]['version'] != version:
        errors.append(f'Expected exactly one {name} {version}')

vendor = Path(__file__).resolve().parent.parent / 'rust' / 'vendor'
for name in ('zcash_client_backend', 'zcash_client_sqlite', 'zcash_pool_migration'):
    for package in packages:
        if package['name'] == name and Path(package['manifest_path']).resolve() != vendor / name / 'Cargo.toml':
            errors.append(f'{name} must use the reviewed local compatibility patch')

# Inspect the resolved protocol, never an unrelated checkout or transitive old
# copy. Reject the former placeholder branch and unscheduled mainnet/testnet.
protocols = [p for p in packages if p['name'] == 'zakura-protocol']
if len(protocols) == 1:
    source = Path(protocols[0]['manifest_path']).parent / 'src' / 'consensus.rs'
    consensus = source.read_text()
    compact = re.sub(r'\s|_', '', consensus).lower()
    for fragment, label in [
        ('networkupgrade::nu7=>some(blockheight(3543405))', 'mainnet activation'),
        ('networkupgrade::nu7=>some(blockheight(4465026))', 'testnet activation'),
        ('constnu7branchid:u32=0x77190ad9;', 'NU7 consensus branch'),
        ('branchid::nu7=>nu7branchid', 'branch encoding'),
        ('networkupgrade::nu8=>some(blockheight(3685000))', 'NU8 mainnet activation'),
        ('networkupgrade::nu8=>some(blockheight(4726000))', 'NU8 testnet activation'),
        ('constnu8branchid:u32=0x42e13092;', 'NU8 consensus branch'),
        ('branchid::nu8=>nu8branchid', 'NU8 branch encoding'),
    ]:
        if fragment not in compact:
            errors.append(f'Resolved protocol lacks the reviewed {label}')

registered = (vendor / 'zcash_client_sqlite/src/wallet/init/migrations.rs').read_text()
if 'drop_zip318_pool_migration' in registered:
    errors.append('The active SQLite migration graph would discard ZIP 318 migration state')
if not (vendor / 'zcash_client_sqlite/src/pool_migration/orchard_ironwood.rs').is_file():
    errors.append('The typed Orchard-to-Ironwood migration store is absent')
service = (vendor / 'zcash_client_backend/src/proto/service.rs').read_text()
if not all(token in service for token in ['pub struct StandardFee', 'pub fee_zat: u64', 'pub estimator_version: u32', 'pub async fn get_standard_fee(', '/cash.z.wallet.sdk.rpc.CompactTxStreamer/GetStandardFee']):
    errors.append('Released lightwallet-protocol StandardFee relay is missing or incompatible')
if errors:
    sys.exit('\n'.join(errors))
print(f'Verified one Common {COMMON} crypto family, published PCZT 0.2.0-rc.1, real NU7/NU8 activations/branches, StandardFee relay, and retained stable migration store.')
