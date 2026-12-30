//! Ryugu domain core: state machines and scheduler rules.
//!
//! This crate is pure logic (no I/O) so the invariants can be
//! property-tested without a database or processes. It also carries
//! the prompts Ryugu ships as agent skills, as compile-time text.

use serde::{Deserialize, Serialize};

pub mod agents;
mod domain;
pub mod skills;
pub mod transcript;

pub use domain::{
    Alternative, AttemptId, DailyTime, DecisionPlan, DetailConfig, DetailSection, DomainError,
    DomainResult, EnqueueRequest, Explanation, IntervalSecs, OperationId, PlannedWork, PreviewStep,
    Priority, RequestId, ScheduleId, ScheduleSpec, ScheduleTiming, SpaceId, SpaceName, TaskBrief,
    TaskId, TaskTitle, UnvalidatedEnqueueRequest, UnvalidatedScheduleSpec, WorkerAssignment,
    WorkerId, WorkerLimit,
};

/// What sets the daemon's own rules off from the request in a worker's brief.
pub const BRIEF_RULES: &str = "\n\n---\nRules (HARNESS.md):\n";

/// Business state of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Held,
    Active,
    Cancelling,
    Done,
    Failed,
    Cancelled,
    NeedsAttention,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Queued => "queued",
            TaskStatus::Held => "held",
            TaskStatus::Active => "active",
            TaskStatus::Cancelling => "cancelling",
            TaskStatus::Done => "done",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
            TaskStatus::NeedsAttention => "needs_attention",
        }
    }

    pub fn from_db_str(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => TaskStatus::Queued,
            "held" => TaskStatus::Held,
            "active" => TaskStatus::Active,
            "cancelling" => TaskStatus::Cancelling,
            "done" => TaskStatus::Done,
            "failed" => TaskStatus::Failed,
            "cancelled" => TaskStatus::Cancelled,
            "needs_attention" => TaskStatus::NeedsAttention,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled
        )
    }

    /// Allowed transitions. Terminal states have no outgoing edges,
    /// except an explicit manual retry (Failed/Cancelled -> Queued),
    /// which the daemon only performs via `retry_task`.
    pub fn can_transition_to(self, next: TaskStatus) -> bool {
        use TaskStatus::{
            Active, Cancelled, Cancelling, Done, Failed, Held, NeedsAttention, Queued,
        };
        match (self, next) {
            (Queued, Held | Active | Cancelled)
            | (Held | NeedsAttention | Failed | Cancelled, Queued)
            | (Held | Cancelling | NeedsAttention, Cancelled)
            | (Active, Cancelling | Done | Failed | NeedsAttention)
            | (Cancelling, NeedsAttention | Done)
            | (NeedsAttention, Failed) => true, // manual retry
            _ => false,
        }
    }
}

/// Execution state of one attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    Preparing,
    Starting,
    Running,
    Stopping,
    Exited,
    Unknown,
}

impl AttemptState {
    pub fn as_str(self) -> &'static str {
        match self {
            AttemptState::Preparing => "preparing",
            AttemptState::Starting => "starting",
            AttemptState::Running => "running",
            AttemptState::Stopping => "stopping",
            AttemptState::Exited => "exited",
            AttemptState::Unknown => "unknown",
        }
    }
    pub fn from_db_str(s: &str) -> Option<Self> {
        Some(match s {
            "preparing" => AttemptState::Preparing,
            "starting" => AttemptState::Starting,
            "running" => AttemptState::Running,
            "stopping" => AttemptState::Stopping,
            "exited" => AttemptState::Exited,
            "unknown" => AttemptState::Unknown,
            _ => return None,
        })
    }
    /// Whether the worker process may still be alive. Such attempts
    /// keep holding their execution slot.
    pub fn may_be_alive(self) -> bool {
        !matches!(self, AttemptState::Exited)
    }
}

/// Scheduler decision inputs, kept pure for testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerState {
    pub paused: bool,
    pub reconcile_complete: bool,
    pub reserved_slots: u32,
    pub worker_limit: WorkerLimit,
}

impl SchedulerState {
    pub fn can_dispatch(&self) -> bool {
        !self.paused && self.reconcile_complete && self.reserved_slots < self.worker_limit.get()
    }
}

/// A queued task as the scheduler sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedTask {
    pub task_id: TaskId,
    pub priority: Priority,
    pub enqueue_seq: i64,
}

/// Pick the next task: highest priority first, FIFO within a priority.
pub fn pick_next(queued: &[QueuedTask]) -> Option<&QueuedTask> {
    queued.iter().max_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| b.enqueue_seq.cmp(&a.enqueue_seq))
    })
}

/// Minimal SHA-256 (FIPS 180-4), used to store capability tokens hashed.
/// Avoids pulling a crypto dependency for this single use.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    h.iter().fold(String::with_capacity(64), |mut out, x| {
        use std::fmt::Write as _;
        let _ = write!(out, "{x:08x}");
        out
    })
}

/// Constant-time equality for token hash comparison.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(&[b'a'; 1000]),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    #[test]
    fn terminal_states_do_not_transition_except_retry() {
        for from in [TaskStatus::Done, TaskStatus::Failed, TaskStatus::Cancelled] {
            for to in [
                TaskStatus::Active,
                TaskStatus::Held,
                TaskStatus::Cancelling,
                TaskStatus::Done,
            ] {
                assert!(!from.can_transition_to(to), "{from:?} -> {to:?}");
            }
        }
        assert!(!TaskStatus::Done.can_transition_to(TaskStatus::Queued));
        assert!(TaskStatus::Failed.can_transition_to(TaskStatus::Queued));
    }

    #[test]
    fn scheduler_respects_limit_and_pause() {
        let s = SchedulerState {
            paused: false,
            reconcile_complete: true,
            reserved_slots: 2,
            worker_limit: WorkerLimit::new(2).unwrap(),
        };
        assert!(!s.can_dispatch());
        assert!(
            SchedulerState {
                reserved_slots: 1,
                ..s
            }
            .can_dispatch()
        );
        assert!(
            !SchedulerState {
                paused: true,
                reserved_slots: 0,
                ..s
            }
            .can_dispatch()
        );
        assert!(
            !SchedulerState {
                reconcile_complete: false,
                reserved_slots: 0,
                ..s
            }
            .can_dispatch()
        );
    }

    #[test]
    fn pick_next_priority_then_fifo() {
        let q = vec![
            QueuedTask {
                task_id: TaskId::from_generated("a"),
                priority: Priority::new(0).unwrap(),
                enqueue_seq: 1,
            },
            QueuedTask {
                task_id: TaskId::from_generated("b"),
                priority: Priority::new(5).unwrap(),
                enqueue_seq: 2,
            },
            QueuedTask {
                task_id: TaskId::from_generated("c"),
                priority: Priority::new(5).unwrap(),
                enqueue_seq: 3,
            },
        ];
        assert_eq!(pick_next(&q).unwrap().task_id.as_str(), "b");
    }

    /// Stateful property test: random operation sequences against a
    /// reference model of the slot/task invariants.
    #[test]
    fn random_sequences_keep_invariants() {
        // Deterministic LCG so failures reproduce.
        let mut seed: u64 = 0x5eed_1234;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        for _round in 0..200 {
            let limit = 1 + next() % 4;
            let mut tasks: Vec<(TaskStatus, bool)> = Vec::new(); // (status, slot held)
            for _step in 0..200 {
                match next() % 6 {
                    0 => tasks.push((TaskStatus::Queued, false)),
                    1 => {
                        // dispatch if scheduler allows
                        let reserved = u32::try_from(tasks.iter().filter(|(_, s)| *s).count())
                            .expect("test task count fits in u32");
                        let sched = SchedulerState {
                            paused: false,
                            reconcile_complete: true,
                            reserved_slots: reserved,
                            worker_limit: WorkerLimit::new(limit).unwrap(),
                        };
                        if sched.can_dispatch()
                            && let Some(t) =
                                tasks.iter_mut().find(|(st, _)| *st == TaskStatus::Queued)
                        {
                            assert!(t.0.can_transition_to(TaskStatus::Active));
                            t.0 = TaskStatus::Active;
                            t.1 = true;
                        }
                    }
                    2 => {
                        // finish a random active task
                        let actives: Vec<usize> = tasks
                            .iter()
                            .enumerate()
                            .filter(|(_, (st, _))| *st == TaskStatus::Active)
                            .map(|(i, _)| i)
                            .collect();
                        if !actives.is_empty() {
                            let i = actives[(next() as usize) % actives.len()];
                            let to = [TaskStatus::Done, TaskStatus::Failed][(next() % 2) as usize];
                            assert!(tasks[i].0.can_transition_to(to));
                            tasks[i].0 = to;
                            tasks[i].1 = false;
                        }
                    }
                    3 => {
                        // cancel queued/held/active
                        if !tasks.is_empty() {
                            let i = (next() as usize) % tasks.len();
                            match tasks[i].0 {
                                TaskStatus::Queued | TaskStatus::Held => {
                                    tasks[i].0 = TaskStatus::Cancelled;
                                }
                                TaskStatus::Active => {
                                    tasks[i].0 = TaskStatus::Cancelling;
                                }
                                TaskStatus::Cancelling => {
                                    tasks[i].0 = TaskStatus::Cancelled;
                                    tasks[i].1 = false;
                                }
                                _ => {}
                            }
                        }
                    }
                    4 => {
                        if !tasks.is_empty() {
                            let i = (next() as usize) % tasks.len();
                            if tasks[i].0 == TaskStatus::Queued {
                                tasks[i].0 = TaskStatus::Held;
                            } else if tasks[i].0 == TaskStatus::Held {
                                tasks[i].0 = TaskStatus::Queued;
                            }
                        }
                    }
                    _ => {
                        // retry terminal-failed
                        if !tasks.is_empty() {
                            let i = (next() as usize) % tasks.len();
                            if tasks[i].0 == TaskStatus::Failed {
                                tasks[i].0 = TaskStatus::Queued;
                            }
                        }
                    }
                }
                // Invariants after every step.
                let reserved = u32::try_from(tasks.iter().filter(|(_, s)| *s).count())
                    .expect("test task count fits in u32");
                assert!(reserved <= limit, "reserved {reserved} > limit {limit}");
                for (st, slot) in &tasks {
                    if *slot {
                        assert!(
                            matches!(st, TaskStatus::Active | TaskStatus::Cancelling),
                            "slot held in state {st:?}"
                        );
                    }
                    if st.is_terminal() {
                        assert!(!slot, "terminal task holds slot");
                    }
                }
            }
        }
    }
}
