// SPDX-License-Identifier: AGPL-3.0-or-later
//! The treat queue (castwright/booth#93): treats viewers have paid for that still have to be
//! ordered, pooled so nobody pays a delivery fee on one drink.
//!
//! - **Kept:** in one file, written before a change is confirmed. If the write fails, the
//!   change doesn't happen, so what's on screen is always what's on disk. A damaged file is
//!   set aside, never overwritten.
//! - **States:** `waiting` for an order, `unfillable` (closed or sold out, until someone swaps
//!   the item or keeps it as a tip), `ordered`, or `tip`. Any state can go back to `waiting`,
//!   so a wrong press is undone the same way.
//! - **Pools:** waiting treats by app and restaurant. A pool is ready when its treats reach
//!   the restaurant's `order_at_cents`, or when the food run comes round, whichever is first.
//! - **Prices** are the menu's rough prices with delivery, so a pool's total is an estimate
//!   and `order_at_cents` is on the same scale.
//! - **Food run:** one moment, not a daily time. It covers the treats that were waiting when
//!   it came; a treat added later waits for its own reason.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How many ordered treats and tips are remembered. Open treats are never dropped.
pub const KEEP_CLOSED: usize = 200;
/// The most treats open at once.
pub const MAX_OPEN: usize = 500;
const MAX_TEXT: usize = 80;
const MAX_MESSAGE: usize = 500;
/// The highest price or order threshold: $1000, the menu's limit too.
const MAX_CENTS: u32 = 100_000;
/// The delivery apps, as the menu names them.
pub const APPS: [&str; 3] = ["doordash", "ubereats", "grubhub"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Waiting,
    /// The restaurant is closed or the item is sold out.
    Unfillable,
    Ordered,
    /// It couldn't be ordered, so it counts as a tip.
    Tip,
}

impl State {
    /// Still needs something done.
    pub fn open(self) -> bool {
        matches!(self, State::Waiting | State::Unfillable)
    }
}

/// What to order, and where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub app: String,
    pub restaurant: String,
    pub name: String,
    /// The menu's rough price with delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_cents: Option<u32>,
}

/// A new treat.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTreat {
    /// Who sent it. Empty: "Anonymous".
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub message: String,
    pub item: Item,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Treat {
    pub id: u64,
    pub from: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    pub item: Item,
    pub state: State,
    pub added_ms: u64,
    /// When it last changed state.
    pub changed_ms: u64,
}

/// When one restaurant's pool is worth ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Threshold {
    pub app: String,
    pub restaurant: String,
    pub order_at_cents: u32,
}

/// Why a pool is, or isn't, ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Ready: it reached `order_at_cents`.
    Reached,
    /// Ready: the food run came round.
    FoodRun,
    /// Waiting: `short_cents` more to go.
    Short,
    /// Waiting: this restaurant has no `order_at_cents`.
    NoThreshold,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pool {
    pub app: String,
    pub restaurant: String,
    pub treats: Vec<u64>,
    /// The priced treats, added up.
    pub total_cents: u32,
    /// How many have no price, and so aren't in the total.
    pub unpriced: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_at_cents: Option<u32>,
    pub ready: bool,
    pub reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_cents: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("no treat {0}")]
    NotFound(u64),
    #[error("{0}")]
    Invalid(String),
    #[error("couldn't save the treat queue: {0}")]
    Io(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct File {
    next_id: u64,
    #[serde(default)]
    treats: Vec<Treat>,
    #[serde(default)]
    thresholds: Vec<Threshold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    food_run_ms: Option<u64>,
}

/// The queue and its file.
#[derive(Debug, Default)]
pub struct TreatQueue {
    path: Option<PathBuf>,
    file: File,
    /// The file couldn't be read: refuse changes rather than write over it.
    blocked: Option<String>,
}

fn invalid(why: impl Into<String>) -> QueueError {
    QueueError::Invalid(why.into())
}

fn text(field: &str, s: &str, max: usize) -> Result<String, QueueError> {
    let s = s.trim();
    if s.chars().count() > max {
        return Err(invalid(format!("{field} is longer than {max} characters")));
    }
    if s.chars().any(|c| c.is_control() && c != '\n') {
        return Err(invalid(format!("{field} has control characters")));
    }
    Ok(s.to_string())
}

fn required(field: &str, s: &str) -> Result<String, QueueError> {
    let s = text(field, s, MAX_TEXT)?;
    if s.is_empty() {
        return Err(invalid(format!("{field} is empty")));
    }
    Ok(s)
}

fn known_app(app: &str) -> Result<(), QueueError> {
    if APPS.contains(&app) {
        Ok(())
    } else {
        Err(invalid("the app isn't doordash, ubereats or grubhub"))
    }
}

/// "Taco  Spot" and "taco spot" are one restaurant.
fn same_place(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    norm(a) == norm(b)
}

impl Item {
    fn checked(self) -> Result<Self, QueueError> {
        known_app(&self.app)?;
        if self.price_cents.is_some_and(|c| c > MAX_CENTS) {
            return Err(invalid("the price is over $1000"));
        }
        Ok(Self {
            restaurant: required("the restaurant", &self.restaurant)?,
            name: required("the treat", &self.name)?,
            price_cents: self.price_cents.filter(|c| *c > 0),
            app: self.app,
        })
    }
}

impl TreatQueue {
    /// Reads the queue from `path`; none yet is fine. A damaged file is moved aside, and the
    /// warning says where. One that can't be read or moved is left alone, and changes are
    /// refused until a restart can read it.
    pub fn open(path: impl Into<PathBuf>) -> (Self, Option<String>) {
        let path = path.into();
        let mut q = Self {
            path: Some(path.clone()),
            ..Self::default()
        };
        let block = |mut q: Self, why: String| {
            q.blocked = Some(why.clone());
            (q, Some(why))
        };
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (q, None),
            Err(e) => return block(q, format!("couldn't read {}: {e}", path.display())),
        };
        match serde_json::from_slice::<File>(&bytes) {
            Ok(f) => {
                q.file = f;
                (q, None)
            }
            Err(e) => {
                let aside = free_name(&path);
                match std::fs::rename(&path, &aside) {
                    Ok(()) => (
                        q,
                        Some(format!(
                            "{}: {e}; moved to {} and starting an empty queue",
                            path.display(),
                            aside.display()
                        )),
                    ),
                    Err(m) => block(
                        q,
                        format!("{} is damaged and couldn't be moved: {m}", path.display()),
                    ),
                }
            }
        }
    }

    /// Every treat kept, oldest first.
    pub fn treats(&self) -> &[Treat] {
        &self.file.treats
    }

    pub fn thresholds(&self) -> &[Threshold] {
        &self.file.thresholds
    }

    pub fn food_run_ms(&self) -> Option<u64> {
        self.file.food_run_ms
    }

    /// Makes a change on a copy, saves it, and only then keeps it.
    fn change<T>(
        &mut self,
        f: impl FnOnce(&mut File) -> Result<T, QueueError>,
    ) -> Result<T, QueueError> {
        if let Some(why) = &self.blocked {
            return Err(QueueError::Io(why.clone()));
        }
        let mut next = self.file.clone();
        let out = f(&mut next)?;
        if let Some(path) = &self.path {
            save(path, &next).map_err(|e| QueueError::Io(e.to_string()))?;
        }
        self.file = next;
        Ok(out)
    }

    /// Adds a waiting treat; returns its id.
    pub fn add(&mut self, new: NewTreat, now_ms: u64) -> Result<u64, QueueError> {
        let item = new.item.checked()?;
        let mut from = text("the name", &new.from, MAX_TEXT)?;
        if from.is_empty() {
            from = "Anonymous".into();
        }
        let message = text("the message", &new.message, MAX_MESSAGE)?;
        self.change(|f| {
            if f.treats.iter().filter(|t| t.state.open()).count() >= MAX_OPEN {
                return Err(invalid(format!("{MAX_OPEN} treats are already waiting")));
            }
            f.next_id += 1;
            f.treats.push(Treat {
                id: f.next_id,
                from,
                message,
                item,
                state: State::Waiting,
                added_ms: now_ms,
                changed_ms: now_ms,
            });
            Ok(f.next_id)
        })
    }

    /// Moves treats to `state`, all of them or none.
    pub fn mark(&mut self, ids: &[u64], state: State, now_ms: u64) -> Result<(), QueueError> {
        if ids.is_empty() {
            return Err(invalid("no treats given"));
        }
        self.change(|f| {
            for id in ids {
                let t = find(f, *id)?;
                if t.state != state {
                    t.state = state;
                    t.changed_ms = now_ms;
                }
            }
            trim(f);
            Ok(())
        })
    }

    /// Orders something else for an open treat; it goes back to waiting.
    pub fn swap(&mut self, id: u64, item: Item, now_ms: u64) -> Result<(), QueueError> {
        let item = item.checked()?;
        self.change(|f| {
            let t = find(f, id)?;
            if !t.state.open() {
                return Err(invalid("that treat is already ordered or a tip"));
            }
            t.item = item;
            t.state = State::Waiting;
            t.changed_ms = now_ms;
            Ok(())
        })
    }

    /// Takes out a treat that was added by mistake.
    pub fn remove(&mut self, id: u64) -> Result<(), QueueError> {
        self.change(|f| {
            find(f, id)?;
            f.treats.retain(|t| t.id != id);
            Ok(())
        })
    }

    /// When a restaurant's pool is worth ordering; `None` clears it.
    pub fn set_threshold(
        &mut self,
        app: &str,
        restaurant: &str,
        order_at_cents: Option<u32>,
    ) -> Result<(), QueueError> {
        known_app(app)?;
        let restaurant = required("the restaurant", restaurant)?;
        if order_at_cents.is_some_and(|c| c == 0 || c > MAX_CENTS) {
            return Err(invalid("the order amount isn't between $0.01 and $1000"));
        }
        self.change(|f| {
            f.thresholds
                .retain(|t| !(t.app == app && same_place(&t.restaurant, &restaurant)));
            if let Some(order_at_cents) = order_at_cents {
                f.thresholds.push(Threshold {
                    app: app.into(),
                    restaurant,
                    order_at_cents,
                });
            }
            Ok(())
        })
    }

    /// Sets the next food run; `None` calls it off.
    pub fn set_food_run(&mut self, at_ms: Option<u64>) -> Result<(), QueueError> {
        self.change(|f| {
            f.food_run_ms = at_ms;
            Ok(())
        })
    }

    /// The waiting treats, pooled: ready ones first, then the oldest treat first.
    pub fn pools(&self, now_ms: u64) -> Vec<Pool> {
        let f = &self.file;
        let mut groups: Vec<Vec<&Treat>> = Vec::new();
        for t in f.treats.iter().filter(|t| t.state == State::Waiting) {
            let same = |g: &&mut Vec<&Treat>| {
                g[0].item.app == t.item.app && same_place(&g[0].item.restaurant, &t.item.restaurant)
            };
            match groups.iter_mut().find(same) {
                Some(g) => g.push(t),
                None => groups.push(vec![t]),
            }
        }
        let run = f.food_run_ms.filter(|at| *at <= now_ms);
        let mut pools: Vec<Pool> = groups
            .into_iter()
            .map(|g| {
                let (app, restaurant) = (&g[0].item.app, &g[0].item.restaurant);
                let total_cents = g
                    .iter()
                    .filter_map(|t| t.item.price_cents)
                    .fold(0u32, u32::saturating_add);
                let order_at_cents = f
                    .thresholds
                    .iter()
                    .find(|t| t.app == *app && same_place(&t.restaurant, restaurant))
                    .map(|t| t.order_at_cents);
                let reached = order_at_cents.is_some_and(|at| total_cents >= at);
                let on_run = run.is_some_and(|at| g.iter().any(|t| t.added_ms <= at));
                let reason = match order_at_cents {
                    _ if reached => Reason::Reached,
                    _ if on_run => Reason::FoodRun,
                    Some(_) => Reason::Short,
                    None => Reason::NoThreshold,
                };
                Pool {
                    app: app.clone(),
                    restaurant: restaurant.clone(),
                    treats: g.iter().map(|t| t.id).collect(),
                    total_cents,
                    unpriced: g.iter().filter(|t| t.item.price_cents.is_none()).count(),
                    order_at_cents,
                    ready: reached || on_run,
                    reason,
                    short_cents: order_at_cents
                        .filter(|_| reason == Reason::Short)
                        .map(|at| at - total_cents),
                }
            })
            .collect();
        pools.sort_by_key(|p| !p.ready);
        pools
    }
}

fn find(f: &mut File, id: u64) -> Result<&mut Treat, QueueError> {
    f.treats
        .iter_mut()
        .find(|t| t.id == id)
        .ok_or(QueueError::NotFound(id))
}

/// Forgets the longest-closed treats past [`KEEP_CLOSED`].
fn trim(f: &mut File) {
    let mut closed: Vec<(u64, u64)> = f
        .treats
        .iter()
        .filter(|t| !t.state.open())
        .map(|t| (t.changed_ms, t.id))
        .collect();
    if closed.len() <= KEEP_CLOSED {
        return;
    }
    closed.sort_unstable();
    closed.truncate(closed.len() - KEEP_CLOSED);
    f.treats
        .retain(|t| !closed.iter().any(|(_, id)| *id == t.id));
}

/// `<path>.bad`, or `.bad2`, … so an earlier one isn't written over.
fn free_name(path: &Path) -> PathBuf {
    let name = |n: u32| {
        let mut s = path.as_os_str().to_owned();
        s.push(if n == 1 {
            ".bad".to_string()
        } else {
            format!(".bad{n}")
        });
        PathBuf::from(s)
    };
    (1..).map(name).find(|p| !p.exists()).unwrap_or(name(1))
}

/// Replaces the file whole, on disk before it returns.
fn save(path: &Path, f: &File) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut out = std::fs::File::create(&tmp)?;
    out.write_all(&serde_json::to_vec_pretty(f)?)?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(app: &str, restaurant: &str, name: &str, price: Option<u32>) -> Item {
        Item {
            app: app.into(),
            restaurant: restaurant.into(),
            name: name.into(),
            price_cents: price,
        }
    }

    fn treat(restaurant: &str, price: Option<u32>) -> NewTreat {
        NewTreat {
            from: "Pat".into(),
            message: String::new(),
            item: item("doordash", restaurant, "Latte", price),
        }
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cw-treatq-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn treats_pool_by_app_and_restaurant() {
        let mut q = TreatQueue::default();
        q.add(treat("Taco Spot", Some(900)), 1).unwrap();
        q.add(treat(" taco  spot", Some(600)), 2).unwrap();
        q.add(treat("Corner Coffee", None), 3).unwrap();
        let mut other = treat("Taco Spot", Some(500));
        other.item.app = "ubereats".into();
        q.add(other, 4).unwrap();
        let p = q.pools(10);
        assert_eq!(p.len(), 3, "same place, other app: its own pool");
        assert_eq!((p[0].treats.clone(), p[0].total_cents), (vec![1, 2], 1500));
        assert_eq!((p[1].total_cents, p[1].unpriced), (0, 1));
        assert!(
            p.iter()
                .all(|p| !p.ready && p.reason == Reason::NoThreshold)
        );
    }

    #[test]
    fn a_pool_is_ready_at_its_amount() {
        let mut q = TreatQueue::default();
        q.add(treat("Corner Coffee", Some(100)), 1).unwrap();
        q.add(treat("Taco Spot", Some(900)), 1).unwrap();
        q.set_threshold("doordash", "TACO SPOT", Some(1500))
            .unwrap();
        let taco = |q: &TreatQueue| {
            let p = q.pools(10);
            p.into_iter().find(|p| p.restaurant == "Taco Spot").unwrap()
        };
        assert_eq!(taco(&q).reason, Reason::Short);
        assert_eq!(taco(&q).short_cents, Some(600));
        q.add(treat("Taco Spot", Some(600)), 2).unwrap();
        assert!(taco(&q).ready && taco(&q).reason == Reason::Reached);
        assert_eq!(q.pools(10)[0].restaurant, "Taco Spot", "ready ones first");
        q.set_threshold("doordash", "Taco Spot", None).unwrap();
        assert_eq!(taco(&q).reason, Reason::NoThreshold);
    }

    #[test]
    fn the_food_run_takes_what_was_waiting_and_nothing_later() {
        let mut q = TreatQueue::default();
        q.add(treat("Taco Spot", Some(900)), 10).unwrap();
        q.set_food_run(Some(100)).unwrap();
        assert!(!q.pools(99)[0].ready);
        assert_eq!(q.pools(100)[0].reason, Reason::FoodRun);
        q.mark(&[1], State::Ordered, 101).unwrap();
        assert!(q.pools(102).is_empty());
        q.add(treat("Taco Spot", Some(900)), 103).unwrap();
        assert!(!q.pools(200)[0].ready, "it came after the run");
        q.set_food_run(None).unwrap();
        assert_eq!(q.food_run_ms(), None);
    }

    #[test]
    fn an_unfillable_treat_is_swapped_or_kept_as_a_tip() {
        let mut q = TreatQueue::default();
        q.add(treat("Taco Spot", Some(900)), 1).unwrap();
        q.mark(&[1], State::Unfillable, 2).unwrap();
        assert!(q.pools(3).is_empty() && q.treats()[0].state.open());
        q.swap(1, item("doordash", "Slice House", "Slice", Some(700)), 3)
            .unwrap();
        assert_eq!(q.pools(4)[0].restaurant, "Slice House");
        q.mark(&[1], State::Tip, 5).unwrap();
        assert!(!q.treats()[0].state.open());
        assert!(q.swap(1, item("doordash", "X", "Y", None), 6).is_err());
        q.mark(&[1], State::Waiting, 7).unwrap();
        assert_eq!(q.pools(8).len(), 1, "undone");
    }

    #[test]
    fn marking_is_all_or_nothing_and_bad_treats_are_refused() {
        let mut q = TreatQueue::default();
        q.add(treat("Taco Spot", Some(0)), 1).unwrap();
        assert_eq!(q.treats()[0].item.price_cents, None);
        assert!(q.mark(&[1, 9], State::Ordered, 2).is_err());
        assert_eq!(q.treats()[0].state, State::Waiting);
        assert!(q.mark(&[], State::Ordered, 2).is_err());
        assert!(q.add(treat("  ", None), 2).is_err());
        assert!(q.add(treat("Taco Spot", Some(100_001)), 2).is_err());
        let mut bad = treat("Taco Spot", None);
        bad.item.app = "postmates".into();
        assert!(q.add(bad, 2).is_err());
        let mut nameless = treat("Taco Spot", None);
        nameless.from = " ".into();
        q.add(nameless, 2).unwrap();
        assert_eq!(q.treats()[1].from, "Anonymous");
        q.remove(2).unwrap();
        assert!(matches!(q.remove(2), Err(QueueError::NotFound(2))));
    }

    #[test]
    fn the_queue_survives_a_restart_and_never_reuses_an_id() {
        let d = dir("restart");
        let path = d.join("treat-queue.json");
        let (mut q, warning) = TreatQueue::open(&path);
        assert!(warning.is_none());
        q.add(treat("Taco Spot", Some(900)), 1).unwrap();
        q.set_threshold("doordash", "Taco Spot", Some(1500))
            .unwrap();
        q.set_food_run(Some(50)).unwrap();
        q.add(treat("Taco Spot", Some(900)), 2).unwrap();
        q.remove(2).unwrap();
        let (mut again, _) = TreatQueue::open(&path);
        assert_eq!(again.treats(), q.treats());
        assert_eq!(again.thresholds(), q.thresholds());
        assert_eq!(again.food_run_ms(), Some(50));
        assert_eq!(again.add(treat("Taco Spot", None), 3).unwrap(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_damaged_file_is_kept_aside_and_a_failed_save_changes_nothing() {
        let d = dir("damaged");
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("treat-queue.json");
        for n in ["treat-queue.json.bad", "treat-queue.json.bad2"] {
            std::fs::write(&path, "{nope").unwrap();
            let (q, warning) = TreatQueue::open(&path);
            assert!(q.treats().is_empty() && warning.unwrap().contains(n));
            assert!(d.join(n).exists());
        }
        // A file that can't be read is left alone, and nothing is written over it.
        std::fs::create_dir(&path).unwrap();
        let (mut q, warning) = TreatQueue::open(&path);
        assert!(warning.is_some());
        assert!(matches!(
            q.add(treat("Taco Spot", None), 1),
            Err(QueueError::Io(_))
        ));
        assert!(q.treats().is_empty());
        let _ = std::fs::remove_dir_all(&d);
        // The folder's place is taken by a file, so the save fails: no treat.
        std::fs::write(&d, "x").unwrap();
        let mut q = TreatQueue {
            path: Some(d.join("treat-queue.json")),
            ..TreatQueue::default()
        };
        assert!(q.add(treat("Taco Spot", None), 1).is_err());
        assert!(q.treats().is_empty());
        let _ = std::fs::remove_file(&d);
    }

    #[test]
    fn old_closed_treats_go_and_open_ones_stay() {
        let mut q = TreatQueue::default();
        q.add(treat("Taco Spot", None), 0).unwrap();
        for n in 0..(KEEP_CLOSED as u64 + 3) {
            let id = q.add(treat("Taco Spot", None), n).unwrap();
            q.mark(&[id], State::Ordered, n + 1).unwrap();
        }
        assert_eq!(q.treats().len(), KEEP_CLOSED + 1);
        assert_eq!(q.treats()[0].id, 1, "still waiting, still here");
        assert_eq!(q.treats()[1].id, 5, "the oldest three are gone");
    }
}
