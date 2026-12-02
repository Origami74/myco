"""Extract exact synchronous planner + std-only dependencies, never a replacement planner.
Only adapter: PublicNodes owns just Inner (no disk/async driver); settings serde
metadata stripped. All decision methods, fields, constants copied verbatim.
"""
import pathlib, re, sys, hashlib
src = pathlib.Path(sys.argv[1]).read_text()
out = pathlib.Path(sys.argv[2])
def block(marker):
    start = src.index(marker)
    brace = src.index('{', start)
    depth = 1
    end = brace + 1
    while depth:
        depth += (src[end] == '{') - (src[end] == '}')
        end += 1
    return src[start:end]
def derived(marker, derive):
    return derive + '\n' + block(marker)
parts = ['use std::collections::{HashMap, HashSet, BTreeSet}; use std::net::SocketAddr; use std::sync::Mutex;']
parts += [src[src.index('pub const SHIPPED_RECOMMENDED:'):src.index('\n];',src.index('pub const SHIPPED_RECOMMENDED:'))+3]]
for name in ['TARGET_LINKS', 'FETCH_EVERY_FOREGROUND_MS', 'FETCH_EVERY_BACKGROUND_MS', 'DIAL_BACKOFF_MIN_MS', 'DIAL_BACKOFF_MAX_MS', 'DIAL_BACKOFF_BACKGROUND_MS', 'DIAL_IN_FLIGHT_MS']:
    parts += [re.search(r'(?:pub )?const '+name+r':[^;]+;', src).group()]
parts += [derived('pub struct Recommended', '#[derive(Debug, Clone, PartialEq, Eq)]'), block('pub fn recommended()')]
parts += [derived('pub struct PublicNodeSettings', '#[derive(Debug, Clone, Default, PartialEq)]'), 'impl PublicNodeSettings {'+block('pub fn is_selected(')+'}']
parts += [derived('pub struct PublicNode {', '#[derive(Debug, Clone, PartialEq, Eq)]'), block('impl PublicNode {')]
for marker, derives in [('pub struct Gate {','Debug, Clone, Copy'),('pub struct TickPlan {','Debug, Default, PartialEq, Eq'),('struct DialState {','Debug, Default, Clone'),('struct FetchStatus {','Debug, Default, Clone'),('struct Inner {','Default')]:
    parts += [derived(marker, '#[derive('+derives+')]')]
parts += ['use std::path::PathBuf;', 'struct PublicNodes { inner: Mutex<Inner> }', 'impl PublicNodes { fn new(_path: PathBuf, settings: PublicNodeSettings) -> Self { Self { inner: Mutex::new(Inner { settings, ..Inner::default() }) } } '+block('fn lock(&self)')+'\n'+block('pub fn plan(')+'}', block('fn backoff_ms(')]
if 'fn connected_membership_uses_all_sources_without_claiming_unknown_peers()' in src:
    parts += ['#[test]\n'+block('fn connected_membership_uses_all_sources_without_claiming_unknown_peers()')]

parts += [pathlib.Path(__file__).with_name('tests.rs').read_text(), pathlib.Path(__file__).with_name('differential.rs').read_text()]
out.write_text('\n\n'.join(parts))
print('source_sha256='+hashlib.sha256(src.encode()).hexdigest())
print('plan_sha256='+hashlib.sha256(block('pub fn plan(').encode()).hexdigest())
print('extracted='+str(out))
