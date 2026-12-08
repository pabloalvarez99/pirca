//! Admission: which lane of a race may start now.
//!
//! Several races can run on one machine at once, each started by someone who knows nothing
//! of the others, and no process outlives a pirca command to keep count. The kernel keeps
//! count instead. The store holds a fixed set of slot files, and a lane that runs holds an
//! exclusive lock on one of them. The kernel drops the lock when the lane's process ends,
//! however it ends, so a slot cannot leak.
//!
//! Slot 0 is given whenever it is free. One lane therefore runs on the machine whatever its
//! load, and a race always goes on. The other slots are given only while the load is under a
//! limit.
//!
//! The load the kernel reports is an average over the last minute, so it has not yet seen a
//! lane that started a few seconds ago. Lanes that looked at that number alone would all
//! start in the same instant, and the load would then pass the limit by as many lanes as
//! were waiting. So each slot file says when its lane was admitted, and a lane counts as one
//! running process for as much of it as the average cannot have seen yet. Admissions are
//! decided one at a time, under a lock on a file of its own, and each decision sees the one
//! before it.

use crate::error::{Context, Result};
use crate::json::Json;
use crate::sys;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// What a machine lets races use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// How many lanes may run on the machine at once, over all races.
    pub slots: usize,
    /// The load under which a lane may take a slot other than slot 0. `None` puts no limit
    /// on the load.
    pub max_load: Option<f64>,
}

/// What admission needs to know about the machine. Tests give it a machine of their own.
pub trait Machine {
    /// The time, in milliseconds since the epoch.
    fn now_ms(&mut self) -> u64;
    /// The load average over the last minute.
    fn load(&mut self) -> f64;
    /// Lets this much time pass.
    fn pause(&mut self, time: Duration);
}

/// The machine pirca runs on.
pub struct Host;

impl Machine for Host {
    fn now_ms(&mut self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64)
    }

    /// A machine whose load cannot be read is taken to have none. The slots still bound
    /// how many lanes run.
    fn load(&mut self) -> f64 {
        fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|text| text.split_whitespace().next()?.parse().ok())
            .unwrap_or(0.0)
    }

    fn pause(&mut self, time: Duration) {
        std::thread::sleep(time);
    }
}

/// A slot, held for as long as this value lives.
#[derive(Debug)]
pub struct Slot {
    /// Which slot it is. Nothing but the tests asks.
    #[cfg_attr(not(test), allow(dead_code))]
    pub number: usize,
    _held: File,
}

/// Why a lane has to wait.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Wait {
    /// Every slot is taken.
    Slots { slots: usize },
    /// The load is at the limit or over it. `load` is what the machine reports, and
    /// `counted` adds the lanes that started too recently for that number to hold them.
    Load { load: f64, counted: f64, limit: f64 },
}

impl Wait {
    /// Whether this is the same kind of wait, so that a waiting lane says so once.
    fn same_reason(&self, other: &Wait) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    /// The fields that say this wait in a JSON object. A lane tells its supervisor with them.
    pub fn to_fields(self) -> Vec<(&'static str, Json)> {
        match self {
            Wait::Slots { slots } => vec![
                ("wait", "slots".into()),
                ("slots", Json::from(slots as u64)),
            ],
            Wait::Load {
                load,
                counted,
                limit,
            } => vec![
                ("wait", "load".into()),
                ("load", Json::Num(load)),
                ("counted", Json::Num(counted)),
                ("limit", Json::Num(limit)),
            ],
        }
    }

    pub fn from_fields(object: &Json) -> Option<Wait> {
        let number = |name: &str| object.get(name).and_then(Json::as_f64);
        match object.get("wait")?.as_str()? {
            "slots" => Some(Wait::Slots {
                slots: object.get("slots")?.as_u64()? as usize,
            }),
            "load" => Some(Wait::Load {
                load: number("load")?,
                counted: number("counted")?,
                limit: number("limit")?,
            }),
            _ => None,
        }
    }
}

/// How often a waiting lane looks again. A look costs a few small reads. The load average
/// itself moves every five seconds, and a slot comes free at any moment.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// The time over which the one-minute load average takes in a change, in milliseconds. The
/// kernel moves the average toward the current count by `1 - exp(-5/60)` every five seconds.
const AVERAGE_MS: f64 = 60_000.0;

/// After this long, less than a twentieth of a lane is still missing from the average.
const SEEN_AFTER_MS: u64 = 180_000;

/// The part of the lanes admitted at these times that the load average does not hold yet.
/// Each lane is taken to add one running process, which is the most a single command can
/// add for certain. A lane that mostly waits adds less, and for a minute or two the load is
/// then counted higher than it is.
pub fn unseen(admitted_ms: &[u64], now_ms: u64) -> f64 {
    admitted_ms
        .iter()
        .map(|admitted| now_ms.saturating_sub(*admitted))
        .filter(|age| *age < SEEN_AFTER_MS)
        .map(|age| (-(age as f64) / AVERAGE_MS).exp())
        .sum()
}

/// Waits for a slot and takes it. `waits` hears why the lane has to wait, once per reason.
/// `doing` is written into the slot file, for whoever looks at it.
pub fn admit(
    dir: &Path,
    limits: &Limits,
    doing: &str,
    machine: &mut dyn Machine,
    mut waits: impl FnMut(&Wait),
) -> Result<Slot> {
    let mut told: Option<Wait> = None;
    loop {
        match try_admit(dir, limits, doing, machine)? {
            Ok(slot) => return Ok(slot),
            Err(wait) => {
                if !told.is_some_and(|told| told.same_reason(&wait)) {
                    waits(&wait);
                    told = Some(wait);
                }
                machine.pause(LOOK_AGAIN);
            }
        }
    }
}

/// Takes a slot if one may be taken now, and says why not otherwise.
pub fn try_admit(
    dir: &Path,
    limits: &Limits,
    doing: &str,
    machine: &mut dyn Machine,
) -> Result<std::result::Result<Slot, Wait>> {
    fs::create_dir_all(dir).context(|| format!("creating {}", dir.display()))?;
    // One admission is decided at a time, so that each sees the lane admitted before it.
    let gate = open(&dir.join("gate"))?;
    sys::lock_file(&gate, true, true).context(|| "locking the gate of the slots".into())?;
    let slots = limits.slots.max(1);
    let now_ms = machine.now_ms();
    if let Some(slot) = take(dir, 0, now_ms, doing)? {
        return Ok(Ok(slot));
    }
    if let Some(limit) = limits.max_load {
        let load = machine.load();
        let counted = load + unseen(&admissions(dir, slots), now_ms);
        if counted >= limit {
            return Ok(Err(Wait::Load {
                load,
                counted,
                limit,
            }));
        }
    }
    for number in 1..slots {
        if let Some(slot) = take(dir, number, now_ms, doing)? {
            return Ok(Ok(slot));
        }
    }
    Ok(Err(Wait::Slots { slots }))
}

fn open(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .context(|| format!("opening {}", path.display()))
}

/// Locks slot `number` if nobody holds it, and writes down who has it now and since when.
fn take(dir: &Path, number: usize, now_ms: u64, doing: &str) -> Result<Option<Slot>> {
    let path = dir.join(number.to_string());
    let mut file = open(&path)?;
    if !sys::lock_file(&file, true, false).context(|| format!("locking {}", path.display()))? {
        return Ok(None);
    }
    let note = Json::object([
        ("pid", Json::from(std::process::id() as u64)),
        ("since", now_ms.into()),
        ("doing", doing.into()),
    ]);
    let written = file
        .set_len(0)
        .and_then(|()| file.seek(SeekFrom::Start(0)))
        .and_then(|_| file.write_all(note.to_string().as_bytes()));
    written.context(|| format!("writing {}", path.display()))?;
    Ok(Some(Slot {
        number,
        _held: file,
    }))
}

/// When the lane of each slot was admitted, for the slots that say. A slot nobody holds
/// still says when its last lane started, and that lane was in the average too.
fn admissions(dir: &Path, slots: usize) -> Vec<u64> {
    (0..slots)
        .filter_map(|number| {
            let mut note = String::new();
            File::open(dir.join(number.to_string()))
                .ok()?
                .read_to_string(&mut note)
                .ok()?;
            Json::parse(&note).ok()?.get("since")?.as_u64()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    /// A machine whose clock moves only when a lane pauses, and whose load a test sets.
    struct Scripted {
        now_ms: u64,
        load: f64,
        paused: u32,
        /// What happens to the load on each pause.
        settle: fn(f64) -> f64,
    }

    impl Scripted {
        fn with_load(load: f64) -> Scripted {
            Scripted {
                now_ms: 1_000_000,
                load,
                paused: 0,
                settle: |load| load,
            }
        }
    }

    impl Machine for Scripted {
        fn now_ms(&mut self) -> u64 {
            self.now_ms
        }

        fn load(&mut self) -> f64 {
            self.load
        }

        fn pause(&mut self, time: Duration) {
            self.now_ms += time.as_millis() as u64;
            self.paused += 1;
            self.load = (self.settle)(self.load);
        }
    }

    const NO_GATE: Limits = Limits {
        slots: 3,
        max_load: None,
    };

    fn number(admitted: Result<std::result::Result<Slot, Wait>>) -> usize {
        admitted.unwrap().unwrap().number
    }

    #[test]
    fn slots_are_given_in_order_until_none_is_left_and_come_back_when_their_lane_ends() {
        let dir = TempDir::new("slots");
        let mut machine = Scripted::with_load(0.0);
        let first = try_admit(dir.path(), &NO_GATE, "a", &mut machine)
            .unwrap()
            .unwrap();
        let second = try_admit(dir.path(), &NO_GATE, "b", &mut machine)
            .unwrap()
            .unwrap();
        let third = try_admit(dir.path(), &NO_GATE, "c", &mut machine)
            .unwrap()
            .unwrap();
        assert_eq!([first.number, second.number, third.number], [0, 1, 2]);
        assert_eq!(
            try_admit(dir.path(), &NO_GATE, "d", &mut machine)
                .unwrap()
                .unwrap_err(),
            Wait::Slots { slots: 3 }
        );
        drop(second);
        assert_eq!(
            number(try_admit(dir.path(), &NO_GATE, "d", &mut machine)),
            1
        );
        // The slot file says who holds it.
        let note = Json::parse(&fs::read_to_string(dir.path().join("1")).unwrap()).unwrap();
        assert_eq!(note.get("doing").and_then(Json::as_str), Some("d"));
        assert_eq!(note.get("since").and_then(Json::as_u64), Some(1_000_000));
    }

    #[test]
    fn one_lane_runs_whatever_the_load_and_the_rest_wait_for_it_to_fall() {
        let dir = TempDir::new("gate");
        let limits = Limits {
            slots: 4,
            max_load: Some(8.0),
        };
        let mut machine = Scripted::with_load(50.0);
        let first = try_admit(dir.path(), &limits, "a", &mut machine)
            .unwrap()
            .unwrap();
        assert_eq!(first.number, 0);
        let waits = try_admit(dir.path(), &limits, "b", &mut machine)
            .unwrap()
            .unwrap_err();
        assert_eq!(
            waits,
            Wait::Load {
                load: 50.0,
                counted: 51.0,
                limit: 8.0
            }
        );
        // Slot 0 comes free, and the next lane gets it without a look at the load.
        drop(first);
        assert_eq!(number(try_admit(dir.path(), &limits, "b", &mut machine)), 0);
    }

    #[test]
    fn a_lane_that_just_started_counts_until_the_average_has_seen_it() {
        assert_eq!(unseen(&[], 5_000), 0.0);
        assert_eq!(unseen(&[5_000], 5_000), 1.0);
        // After one minute the average holds 63 percent of a lane, and 37 percent is missing.
        assert!((unseen(&[0], 60_000) - 0.3679).abs() < 0.0001);
        // After three minutes the lane is all in the average. A clock that went back is no reason to count less.
        assert_eq!(unseen(&[0], 180_000), 0.0);
        assert_eq!(unseen(&[9_000], 5_000), 1.0);
        assert!((unseen(&[0, 30_000, 60_000], 60_000) - (0.3679 + 0.6065 + 1.0)).abs() < 0.0001);
    }

    #[test]
    fn lanes_that_wait_for_the_same_reading_do_not_all_start_on_it() {
        let dir = TempDir::new("herd");
        // The load is 2 under the limit. Four lanes are waiting behind slot 0.
        let limits = Limits {
            slots: 8,
            max_load: Some(6.0),
        };
        let mut machine = Scripted::with_load(4.0);
        let _zero = try_admit(dir.path(), &limits, "first", &mut machine)
            .unwrap()
            .unwrap();
        let mut held = Vec::new();
        let mut refused = 0;
        for lane in 0..4 {
            match try_admit(dir.path(), &limits, &format!("lane {lane}"), &mut machine).unwrap() {
                Ok(slot) => held.push(slot),
                Err(wait) => {
                    assert!(matches!(wait, Wait::Load { .. }));
                    refused += 1;
                }
            }
        }
        // Slot 0 started this instant and counts as 1, so the load stands at 5. One more
        // lane fits under 6. The reading of 4 alone would have let all four in.
        assert_eq!((held.len(), refused), (1, 3));
        // A minute later the average holds most of both, and there is room for one more.
        machine.now_ms += 60_000;
        machine.load = 4.5;
        assert_eq!(
            number(try_admit(dir.path(), &limits, "later", &mut machine)),
            2
        );
        assert!(try_admit(dir.path(), &limits, "last", &mut machine)
            .unwrap()
            .is_err());
    }

    #[test]
    fn a_waiting_lane_says_why_once_and_starts_when_it_may() {
        let dir = TempDir::new("wait");
        let limits = Limits {
            slots: 2,
            max_load: Some(8.0),
        };
        let mut machine = Scripted::with_load(20.0);
        machine.settle = |load| load - 5.0;
        let _zero = try_admit(dir.path(), &limits, "first", &mut machine)
            .unwrap()
            .unwrap();
        let mut heard = Vec::new();
        let slot = admit(dir.path(), &limits, "second", &mut machine, |wait| {
            heard.push(*wait)
        })
        .unwrap();
        assert_eq!(slot.number, 1);
        // 20 and one lane just started make 21. It fell by 5 with every look, and the lane
        // that holds slot 0 counted for a little less each time, until the sum was under 8.
        assert_eq!(
            heard,
            [Wait::Load {
                load: 20.0,
                counted: 21.0,
                limit: 8.0
            }]
        );
        assert_eq!((machine.paused, machine.load), (3, 5.0));
    }

    #[test]
    fn a_wait_reads_back_as_it_was_written() {
        for wait in [
            Wait::Slots { slots: 16 },
            Wait::Load {
                load: 76.72,
                counted: 77.5,
                limit: 16.0,
            },
            Wait::Load {
                load: 0.0,
                counted: 0.25,
                limit: 0.0,
            },
        ] {
            let written = Json::object(wait.to_fields()).to_string();
            assert_eq!(
                Wait::from_fields(&Json::parse(&written).unwrap()),
                Some(wait),
                "{written}"
            );
        }
        assert_eq!(
            Wait::from_fields(&Json::parse(r#"{"wait":"weather"}"#).unwrap()),
            None
        );
    }

    #[test]
    fn a_machine_with_one_slot_runs_one_lane() {
        let dir = TempDir::new("one");
        let limits = Limits {
            slots: 1,
            max_load: None,
        };
        let mut machine = Scripted::with_load(0.0);
        let _only = try_admit(dir.path(), &limits, "a", &mut machine)
            .unwrap()
            .unwrap();
        assert_eq!(
            try_admit(dir.path(), &limits, "b", &mut machine)
                .unwrap()
                .unwrap_err(),
            Wait::Slots { slots: 1 }
        );
    }
}
