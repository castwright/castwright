// SPDX-License-Identifier: AGPL-3.0-or-later
//! The guest send's way out (#484): a PipeWire virtual mic a call app like Discord picks as
//! its input, and the unit that plays the guest bus into it.
//!
//! The mic is a `pw-loopback` with an `Audio/Sink` on one side (`castwright-guest-send`, which
//! the bus plays into) and an `Audio/Source` on the other (`castwright-guest`, "Castwright
//! guest", the mic). That's PipeWire's own recipe for a virtual source, and both ends are
//! ordinary devices to WirePlumber, so the bus's player links to the sink the way it links to
//! headphones. The process lives as long as the mic: stopping the unit or the engine takes the
//! mic away.
//!
//! PipeWire is reached through [`PipeWire`], so the logic here runs in tests with a stand-in.
//! Linux only; elsewhere the guest bus mixes and meters but has nowhere to play.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use castwright_core::unit::{Unit, UnitHealth};

pub use castwright_core::audio::{
    GUEST_BUS, GUEST_SINK_NODE, GUEST_SOURCE_NAME, GUEST_SOURCE_NODE,
};

/// A process the mic lives in.
pub trait Process: Send {
    /// Whether it's still running.
    fn alive(&mut self) -> bool;
    /// Stop it and wait for it.
    fn kill(&mut self);
}

/// What the mic needs from PipeWire: a process started, and the graph's node names.
pub trait PipeWire: Send {
    fn spawn(&mut self, program: &str, args: &[String]) -> Result<Box<dyn Process>, String>;
    /// Every node's `node.name` right now; `None` when PipeWire can't be asked.
    fn nodes(&mut self) -> Option<Vec<String>>;
    /// Stop a guest mic left by an engine that was killed (its `pw-loopback` outlived it),
    /// never one a running engine owns. Says what it stopped, if anything.
    fn clear_orphans(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// A virtual mic: made, watched and taken away.
pub trait VirtualMic: Send {
    /// Make it, returning once it's there to play into.
    fn create(&mut self) -> Result<(), String>;
    /// Whether it's still there.
    fn alive(&mut self) -> bool;
    /// Take it away. Fine to call when it isn't there.
    fn remove(&mut self);
}

/// `pw-loopback`'s arguments for the guest mic.
pub fn loopback_args() -> Vec<String> {
    vec![
        "--capture-props".into(),
        format!(
            "media.class=Audio/Sink node.name={GUEST_SINK_NODE} \
             node.description=\"{GUEST_SOURCE_NAME} (send)\" audio.position=[FL FR]"
        ),
        "--playback-props".into(),
        format!(
            "media.class=Audio/Source node.name={GUEST_SOURCE_NODE} \
             node.description=\"{GUEST_SOURCE_NAME}\" audio.position=[FL FR]"
        ),
    ]
}

/// The guest mic as a `pw-loopback` process.
pub struct LoopbackMic {
    pw: Box<dyn PipeWire>,
    process: Option<Box<dyn Process>>,
    /// How long the mic gets to show up, and an old one to go.
    timeout: Duration,
    poll: Duration,
}

impl LoopbackMic {
    pub fn new(pw: Box<dyn PipeWire>) -> Self {
        Self {
            pw,
            process: None,
            timeout: Duration::from_secs(5),
            poll: Duration::from_millis(100),
        }
    }

    /// The real thing: `pw-loopback`, and `pw-dump` to see the graph.
    pub fn system() -> Self {
        Self::new(Box::new(SystemPipeWire))
    }

    pub fn with_timeout(mut self, timeout: Duration, poll: Duration) -> Self {
        self.timeout = timeout;
        self.poll = poll;
        self
    }

    /// How many of the mic's two nodes are in the graph.
    fn present(&mut self) -> Result<usize, String> {
        let nodes = self
            .pw
            .nodes()
            .ok_or("can't see PipeWire's graph (pw-dump failed); is PipeWire running?")?;
        Ok([GUEST_SINK_NODE, GUEST_SOURCE_NODE]
            .iter()
            .filter(|n| nodes.iter().any(|m| m == *n))
            .count())
    }

    fn wait_for(
        &mut self,
        mut done: impl FnMut(&mut Self) -> Result<bool, String>,
    ) -> Result<bool, String> {
        let t0 = Instant::now();
        loop {
            if done(self)? {
                return Ok(true);
            }
            if t0.elapsed() >= self.timeout {
                return Ok(false);
            }
            std::thread::sleep(self.poll);
        }
    }
}

impl VirtualMic for LoopbackMic {
    fn create(&mut self) -> Result<(), String> {
        self.remove();
        // An engine that was killed (`kill -9`, a crash) leaves its `pw-loopback` running:
        // stop that one, but never a mic another engine still owns.
        if self.present()? > 0 {
            for what in self.pw.clear_orphans() {
                tracing::info!("guest send: stopped {what}, left by an engine that's gone");
            }
        }
        // One of ours that's just been stopped can take a moment to leave the graph. One
        // that stays belongs to someone else, most likely another engine: two mics with the
        // same name would leave Discord and the player guessing.
        if !self.wait_for(|m| Ok(m.present()? == 0))? {
            return Err(format!(
                "PipeWire already has a `{GUEST_SOURCE_NODE}` node, and another running engine owns \
                 it: only one engine can run a guest send"
            ));
        }
        self.process = Some(self.pw.spawn("pw-loopback", &loopback_args())?);
        let up = self.wait_for(|m| {
            if !m.process.as_mut().is_some_and(|p| p.alive()) {
                return Err("pw-loopback exited before the guest mic showed up".into());
            }
            Ok(m.present()? == 2)
        });
        match up {
            Ok(true) => Ok(()),
            Ok(false) => {
                self.remove();
                Err(format!(
                    "the guest mic didn't show up in PipeWire within {:?}",
                    self.timeout
                ))
            }
            Err(e) => {
                self.remove();
                Err(e)
            }
        }
    }

    fn alive(&mut self) -> bool {
        self.process.as_mut().is_some_and(|p| p.alive())
    }

    fn remove(&mut self) {
        if let Some(mut p) = self.process.take() {
            p.kill();
        }
    }
}

impl Drop for LoopbackMic {
    fn drop(&mut self) {
        self.remove();
    }
}

/// PipeWire's own tools.
struct SystemPipeWire;

struct Child(std::process::Child);

impl Process for Child {
    fn alive(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.kill();
    }
}

impl PipeWire for SystemPipeWire {
    fn spawn(&mut self, program: &str, args: &[String]) -> Result<Box<dyn Process>, String> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Not PR_SET_PDEATHSIG: that fires when the *thread* that started it ends, and the
        // supervisor starts units from threads that come and go. The engine stopping (or the
        // unit) kills it; one left by an engine that was killed is named in `create`'s error.
        cmd.spawn()
            .map(|c| Box::new(Child(c)) as Box<dyn Process>)
            .map_err(|e| format!("can't start {program}: {e}"))
    }

    fn nodes(&mut self) -> Option<Vec<String>> {
        Some(node_names(&crate::audio_devices::pw_dump()?))
    }

    fn clear_orphans(&mut self) -> Vec<String> {
        let Some(dump) = crate::audio_devices::pw_dump() else {
            return Vec::new();
        };
        let mut stopped = Vec::new();
        for pid in guest_pids(&dump) {
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let parent = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| parent_pid(&s))
                .and_then(|pp| std::fs::read_to_string(format!("/proc/{pp}/comm")).ok());
            if !orphaned_guest_loopback(&cmdline, parent.as_deref()) {
                continue;
            }
            let ok = Command::new("kill")
                .arg(pid.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                stopped.push(format!("pw-loopback (pid {pid})"));
            }
        }
        stopped
    }
}

/// The process ids behind the guest mic's nodes in a `pw-dump` document
/// (`application.process.id`).
pub fn guest_pids(dump: &serde_json::Value) -> Vec<u32> {
    let mut pids: Vec<u32> = dump
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|o| o["type"].as_str().is_some_and(|t| t.ends_with(":Node")))
        .filter(|o| {
            matches!(
                o["info"]["props"]["node.name"].as_str(),
                Some(GUEST_SINK_NODE | GUEST_SOURCE_NODE)
            )
        })
        .filter_map(|o| {
            let p = &o["info"]["props"]["application.process.id"];
            p.as_u64()
                .or_else(|| p.as_str()?.parse().ok())
                .and_then(|p| u32::try_from(p).ok())
        })
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// The parent's pid from a `/proc/<pid>/stat` line: the field after the `(comm)`, which may
/// itself hold spaces and parentheses.
pub fn parent_pid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Whether a process is a guest mic `pw-loopback` whose engine is gone: its command line is
/// `pw-loopback` with the guest sink's name, and its parent (if any) isn't a Castwright engine.
/// `comm` is cut to 15 characters, so the engine shows as `castwright-engi`.
pub fn orphaned_guest_loopback(cmdline: &[u8], parent_comm: Option<&str>) -> bool {
    let mut args = cmdline.split(|b| *b == 0).filter(|a| !a.is_empty());
    let is_loopback = args
        .next()
        .and_then(|a| std::str::from_utf8(a).ok())
        .is_some_and(|a| a.rsplit('/').next() == Some("pw-loopback"));
    let ours = args.any(|a| {
        std::str::from_utf8(a).is_ok_and(|a| a.contains(&format!("node.name={GUEST_SINK_NODE} ")))
    });
    let engine_alive = parent_comm.is_some_and(|c| c.trim().starts_with("castwright-engi"));
    is_loopback && ours && !engine_alive
}

/// Every node's `node.name` in a `pw-dump` document.
pub fn node_names(dump: &serde_json::Value) -> Vec<String> {
    dump.as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|o| o["type"].as_str().is_some_and(|t| t.ends_with(":Node")))
        .filter_map(|o| o["info"]["props"]["node.name"].as_str().map(str::to_string))
        .collect()
}

/// The guest send's unit, `bus:guest`: the virtual mic and the player that feeds it. Run on
/// its own, so Discord, the mic or the player going away fails this unit (and it retries)
/// while the mixer never notices.
pub struct GuestUnit {
    mic: Box<dyn VirtualMic>,
    output: Box<dyn Unit>,
    running: bool,
}

impl GuestUnit {
    pub fn new(mic: Box<dyn VirtualMic>, output: Box<dyn Unit>) -> Self {
        Self {
            mic,
            output,
            running: false,
        }
    }
}

impl Unit for GuestUnit {
    fn start(&mut self) -> Result<(), String> {
        self.mic.create()?;
        if let Err(e) = self.output.start() {
            self.mic.remove();
            return Err(e);
        }
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) {
        self.running = false;
        self.output.stop();
        self.mic.remove();
    }

    fn health(&mut self) -> UnitHealth {
        if self.running && !self.mic.alive() {
            return UnitHealth::Failed("the guest mic went away (pw-loopback exited)".into());
        }
        self.output.health()
    }

    fn metrics(&self) -> Vec<(&'static str, f64)> {
        self.output.metrics()
    }

    fn labels(&self) -> Vec<(&'static str, String)> {
        self.output.labels()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A pretend graph: the nodes in it and what's been run.
    #[derive(Default)]
    struct Graph {
        nodes: Vec<String>,
        spawned: Vec<(String, Vec<String>)>,
        /// Whether a spawned loopback adds its nodes, and stays up.
        loopback_works: bool,
        alive: bool,
        killed: usize,
        reachable: bool,
        /// The guest nodes already there belong to a dead engine's `pw-loopback`.
        orphaned: bool,
        cleared: usize,
    }

    #[derive(Clone)]
    struct FakePw(Arc<Mutex<Graph>>);
    struct FakeProcess(Arc<Mutex<Graph>>);

    impl Process for FakeProcess {
        fn alive(&mut self) -> bool {
            self.0.lock().unwrap().alive
        }
        fn kill(&mut self) {
            let mut g = self.0.lock().unwrap();
            g.alive = false;
            g.killed += 1;
            g.nodes
                .retain(|n| n != GUEST_SINK_NODE && n != GUEST_SOURCE_NODE);
        }
    }

    impl PipeWire for FakePw {
        fn spawn(&mut self, program: &str, args: &[String]) -> Result<Box<dyn Process>, String> {
            let mut g = self.0.lock().unwrap();
            g.spawned.push((program.into(), args.to_vec()));
            g.alive = g.loopback_works;
            if g.loopback_works {
                g.nodes.push(GUEST_SINK_NODE.into());
                g.nodes.push(GUEST_SOURCE_NODE.into());
            }
            Ok(Box::new(FakeProcess(self.0.clone())))
        }
        fn nodes(&mut self) -> Option<Vec<String>> {
            let g = self.0.lock().unwrap();
            g.reachable.then(|| g.nodes.clone())
        }
        fn clear_orphans(&mut self) -> Vec<String> {
            let mut g = self.0.lock().unwrap();
            if !g.orphaned {
                return Vec::new();
            }
            g.orphaned = false;
            g.cleared += 1;
            g.nodes
                .retain(|n| n != GUEST_SINK_NODE && n != GUEST_SOURCE_NODE);
            vec!["pw-loopback (pid 4242)".into()]
        }
    }

    fn graph(loopback_works: bool) -> (Arc<Mutex<Graph>>, LoopbackMic) {
        let g = Arc::new(Mutex::new(Graph {
            nodes: vec!["alsa_output.usb-EarPods".into()],
            loopback_works,
            reachable: true,
            ..Default::default()
        }));
        let mic = LoopbackMic::new(Box::new(FakePw(g.clone())))
            .with_timeout(Duration::from_millis(200), Duration::from_millis(10));
        (g, mic)
    }

    #[test]
    fn the_mic_is_a_loopback_from_a_sink_to_a_named_source() {
        let args = loopback_args();
        assert_eq!(args[0], "--capture-props");
        assert!(args[1].starts_with("media.class=Audio/Sink node.name=castwright-guest-send "));
        assert_eq!(args[2], "--playback-props");
        assert!(args[3].starts_with("media.class=Audio/Source node.name=castwright-guest "));
        assert!(
            args[3].contains("node.description=\"Castwright guest\""),
            "{}",
            args[3]
        );
    }

    #[test]
    fn the_mic_is_made_watched_and_taken_away() {
        let (g, mut mic) = graph(true);
        mic.create().unwrap();
        assert!(mic.alive());
        {
            let g = g.lock().unwrap();
            assert_eq!(g.spawned.len(), 1);
            assert_eq!(g.spawned[0].0, "pw-loopback");
            assert!(g.nodes.iter().any(|n| n == GUEST_SOURCE_NODE));
        }
        // Made again (a restart): the old one goes first.
        mic.create().unwrap();
        assert_eq!(g.lock().unwrap().killed, 1);
        mic.remove();
        assert!(!mic.alive());
        let g = g.lock().unwrap();
        assert_eq!(g.killed, 2);
        assert_eq!(g.nodes, ["alsa_output.usb-EarPods"]);
    }

    #[test]
    fn a_mic_left_by_a_killed_engine_is_cleared_and_made_again() {
        let (g, mut mic) = graph(true);
        {
            let mut g = g.lock().unwrap();
            g.nodes.push(GUEST_SINK_NODE.into());
            g.nodes.push(GUEST_SOURCE_NODE.into());
            g.orphaned = true;
        }
        mic.create().unwrap();
        assert!(mic.alive());
        let (cleared, spawned) = {
            let g = g.lock().unwrap();
            (g.cleared, g.spawned.len())
        };
        assert_eq!(cleared, 1);
        assert_eq!(spawned, 1, "one new mic");
    }

    #[test]
    fn only_a_guest_loopback_whose_engine_is_gone_counts_as_left_behind() {
        let ours: Vec<u8> = std::iter::once("/usr/bin/pw-loopback".to_string())
            .chain(loopback_args())
            .flat_map(|a| a.into_bytes().into_iter().chain([0]))
            .collect();
        // Reparented to systemd (or init): the engine's gone.
        assert!(orphaned_guest_loopback(&ours, Some("systemd\n")));
        assert!(orphaned_guest_loopback(&ours, None));
        // A running engine owns it: leave it alone.
        assert!(!orphaned_guest_loopback(&ours, Some("castwright-engi\n")));
        // Someone's own pw-loopback, or not pw-loopback at all.
        let other = b"pw-loopback\0--capture-props\0node.name=my-loop \0".to_vec();
        assert!(!orphaned_guest_loopback(&other, Some("systemd")));
        let not = b"/usr/bin/sleep\0node.name=castwright-guest-send \0".to_vec();
        assert!(!orphaned_guest_loopback(&not, Some("systemd")));
    }

    #[test]
    fn the_guest_pids_and_parent_come_from_pw_dump_and_proc() {
        let dump = serde_json::json!([
            {"type": "PipeWire:Interface:Node", "info": {"props": {
                "node.name": GUEST_SINK_NODE, "application.process.id": 4242}}},
            {"type": "PipeWire:Interface:Node", "info": {"props": {
                "node.name": GUEST_SOURCE_NODE, "application.process.id": "4242"}}},
            {"type": "PipeWire:Interface:Node", "info": {"props": {
                "node.name": "alsa_output.usb-EarPods", "application.process.id": 900}}},
            {"type": "PipeWire:Interface:Client", "info": {"props": {
                "node.name": GUEST_SINK_NODE, "application.process.id": 1}}}
        ]);
        assert_eq!(guest_pids(&dump), [4242]);
        assert_eq!(parent_pid("4242 (pw-loopback) S 1 4242 4242 0 -1"), Some(1));
        assert_eq!(parent_pid("77 (a (weird) name) S 1234 77 77"), Some(1234));
        assert_eq!(parent_pid("garbage"), None);
    }

    #[test]
    fn someone_elses_mic_or_no_pipewire_is_an_error_not_a_second_mic() {
        let (g, mut mic) = graph(true);
        g.lock().unwrap().nodes.push(GUEST_SOURCE_NODE.into());
        let e = mic.create().unwrap_err();
        assert!(e.contains("another running engine owns"), "{e}");
        assert!(g.lock().unwrap().spawned.is_empty());

        let (g, mut mic) = graph(true);
        g.lock().unwrap().reachable = false;
        let e = mic.create().unwrap_err();
        assert!(e.contains("pw-dump"), "{e}");
    }

    #[test]
    fn a_loopback_that_never_shows_up_is_cleaned_up() {
        let (g, mut mic) = graph(false);
        let e = mic.create().unwrap_err();
        assert!(e.contains("exited"), "{e}");
        assert_eq!(g.lock().unwrap().killed, 1);
        assert!(!mic.alive());
    }

    #[test]
    fn node_names_come_from_a_dump() {
        let dump = serde_json::json!([
            {"type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "castwright-guest"}}},
            {"type": "PipeWire:Interface:Port", "info": {"props": {"node.name": "nope"}}},
            {"type": "PipeWire:Interface:Node", "info": {"props": {}}}
        ]);
        assert_eq!(node_names(&dump), ["castwright-guest"]);
    }

    /// An output that counts what's done to it.
    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<(usize, usize, bool)>>);

    impl Unit for Output {
        fn start(&mut self) -> Result<(), String> {
            let mut o = self.0.lock().unwrap();
            o.0 += 1;
            if o.2 {
                Err("no such device".into())
            } else {
                Ok(())
            }
        }
        fn stop(&mut self) {
            self.0.lock().unwrap().1 += 1;
        }
        fn health(&mut self) -> UnitHealth {
            UnitHealth::Live { fps: None }
        }
    }

    #[test]
    fn the_unit_fails_when_the_mic_goes_and_cleans_up_after_itself() {
        let (g, mic) = graph(true);
        let out = Output::default();
        let mut unit = GuestUnit::new(Box::new(mic), Box::new(out.clone()));
        unit.start().unwrap();
        assert_eq!(unit.health(), UnitHealth::Live { fps: None });

        // pw-loopback dies (killed by hand, say): the unit fails, and the supervisor
        // restarts it.
        g.lock().unwrap().alive = false;
        assert!(matches!(unit.health(), UnitHealth::Failed(e) if e.contains("went away")));
        unit.stop();
        unit.start().unwrap();
        assert_eq!(unit.health(), UnitHealth::Live { fps: None });
        unit.stop();
        assert_eq!(*out.0.lock().unwrap(), (2, 2, false));
        assert_eq!(g.lock().unwrap().nodes, ["alsa_output.usb-EarPods"]);
    }

    #[test]
    fn a_player_that_wont_start_takes_the_mic_away_with_it() {
        let (g, mic) = graph(true);
        let out = Output::default();
        out.0.lock().unwrap().2 = true;
        let mut unit = GuestUnit::new(Box::new(mic), Box::new(out));
        assert_eq!(unit.start().unwrap_err(), "no such device");
        let g = g.lock().unwrap();
        assert_eq!(g.killed, 1);
        assert_eq!(g.nodes, ["alsa_output.usb-EarPods"]);
    }

    /// The real thing, where there's a PipeWire to talk to: `CASTWRIGHT_LIVE_PIPEWIRE=1`.
    #[test]
    fn the_real_mic_shows_up_in_pipewire_and_goes_away() {
        if std::env::var_os("CASTWRIGHT_LIVE_PIPEWIRE").is_none() {
            eprintln!("skipping: set CASTWRIGHT_LIVE_PIPEWIRE=1 on a machine running PipeWire");
            return;
        }
        let mut mic = LoopbackMic::system();
        mic.create().unwrap();
        let nodes = SystemPipeWire.nodes().unwrap();
        assert!(nodes.iter().any(|n| n == GUEST_SOURCE_NODE), "{nodes:?}");
        assert!(nodes.iter().any(|n| n == GUEST_SINK_NODE), "{nodes:?}");
        mic.remove();
        let t0 = Instant::now();
        while SystemPipeWire
            .nodes()
            .unwrap()
            .iter()
            .any(|n| n == GUEST_SOURCE_NODE)
        {
            assert!(t0.elapsed() < Duration::from_secs(5), "the mic stayed");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
