#[test]
fn differential_matrix() {
    use std::fmt::Write;
    let mut snapshot = String::new();
    let names = [SHIPPED_RECOMMENDED[0].1, SHIPPED_RECOMMENDED[1].1, "a", "b", "c", "unknown"];
    let mut seed = 42u64;
    for case in 0..4096 {
        let mut next = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); seed >> 32 };
        let p = state();
        let now = [1, 29999, 30000, 60000, 300000, 600000, 3600000][next() as usize % 7];
        let gate = Gate { offline_only: next()%2 == 0, internet_down: next()%2 == 0, node_live: next()%2 == 0 };
        let mut connected = HashSet::new();
        {
            let mut s = p.lock();
            s.settings.enabled = next()%2 == 0;
            s.foreground = next()%2 == 0;
            s.fetch.running = next()%2 == 0;
            s.fetch_requested = next()%2 == 0;
            s.fetch.last_ms = next()%1000000;
            for name in names {
                if next()%2 == 0 { let mut n = node(name, next()%200); n.valid_until = next()%4000; if next()%3 == 0 {n.udp = vec!["[2001:4860::1]:2121".parse().unwrap()];} s.directory.insert(name.into(), n); }
                if next()%2 == 0 {s.settings.added.insert(name.into());}
                if next()%2 == 0 {s.settings.preselected.insert(name.into(), 0);}
                if next()%2 == 0 {s.settings.removed.insert(name.into());}
                if next()%2 == 0 {s.dials.insert(name.into(), DialState {last_attempt_ms: next()%600000, failures: (next()%12) as u32, last_error:"error".into()});}
                if next()%2 == 0 {connected.insert(name.into());}
            }
        }
        // Multiple sequential ticks also compare mutations/backoff/in-flight.
        for delta in [0, 1, 30000, 300000] {
            let plan = p.plan(now+delta, gate, &connected);
            let s = p.lock();
            let mut dials: Vec<_> = s.dials.iter().collect(); dials.sort_by_key(|(k,_)| *k);
            writeln!(snapshot, "{case} {delta} {plan:?} requested={} dials={dials:?}", s.fetch_requested).unwrap();
        }
    }
    if let Ok(path) = std::env::var("SNAPSHOT") { std::fs::write(path, snapshot).unwrap(); }
    println!("differential: 4096 fixtures x 4 sequential ticks");
}
