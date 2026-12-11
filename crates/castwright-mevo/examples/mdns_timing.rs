//! How long until a Mevo is found at a host (a diagnostic): `mdns_timing [host]`.
fn main() {
    let host = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "192.168.7.33".into());
    let t0 = std::time::Instant::now();
    let w = castwright_mevo::status::Watcher::start(Box::new(|_, _| {})).unwrap();
    while t0.elapsed().as_secs() < 15 {
        if let Some(s) = w.at(&host) {
            println!(
                "{:.2}s: {} at {:?}",
                t0.elapsed().as_secs_f64(),
                s.instance,
                s.addresses
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    println!("not found at {host} in 15 s");
}
