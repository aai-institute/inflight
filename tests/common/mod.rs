#![allow(dead_code)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Debug;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use inflight::{
    Closed, Ended, Interrupt, Interrupting, Interruption, Level, Listen, Nests, Opened, Progress,
    Reports,
};

/// A scope named by its string, reporting numbered events: the vocabulary most tests need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Named(pub &'static str);

impl Reports for Named {
    type Event = u64;
    fn name(&self) -> &'static str {
        self.0
    }
}

/// The root most tests run their call under.
pub const CALL: Named = Named("call");

/// An algorithm's error: its own, or the interruption that cut it short.
#[derive(Debug, PartialEq)]
pub enum Failure {
    Bad,
    Interrupted(Interruption),
}

impl From<Interruption> for Failure {
    fn from(reason: Interruption) -> Self {
        Failure::Interrupted(reason)
    }
}

impl Interrupting for Failure {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Failure::Interrupted(reason) => Some(*reason),
            Failure::Bad => None,
        }
    }
}

/// What a [`Recorder`] sends; parent `0` is above the calls' roots.
#[derive(Clone, Debug, PartialEq)]
pub enum Message<S: Reports> {
    Opened { id: u64, parent: u64, scope: S },
    Progress { id: u64, progress: Progress },
    Event { id: u64, event: S::Event },
    Closed { id: u64, closed: Closed },
}

/// Sends what a call of any vocabulary `S` reads as [`Nests`] reports to its [`Recording`].
#[derive(Debug)]
pub struct Recorder<S: Reports> {
    ids: Arc<AtomicU64>,
    id: u64,
    sender: Sender<Message<S>>,
}

/// Receives what a [`Recorder`] sent, on whichever thread drains it.
#[derive(Debug)]
pub struct Recording<S: Reports>(Receiver<Message<S>>);

/// What one scope reported.
#[derive(Clone, Debug, PartialEq)]
pub struct Recorded<S: Reports> {
    pub events: Vec<S::Event>,
    pub progress: Option<Progress>,
    pub children: Vec<(S, Recorded<S>)>,
    pub closed: Option<Closed>,
}

impl<S: Reports> Default for Recorded<S> {
    fn default() -> Self {
        Self {
            events: Vec::new(),
            progress: None,
            children: Vec::new(),
            closed: None,
        }
    }
}

impl<S: Reports> Recorded<S> {
    /// How the scope ended, if it closed.
    pub fn ended(&self) -> Option<Ended> {
        self.closed.map(|closed| closed.ended)
    }
}

impl<S: Reports> Recorder<S> {
    pub fn new() -> (Self, Recording<S>) {
        let (sender, receiver) = mpsc::channel();
        let recorder = Self {
            ids: Arc::new(AtomicU64::new(1)),
            id: 0,
            sender,
        };
        (recorder, Recording(receiver))
    }

    fn send(&self, message: Message<S>) {
        let _ = self.sender.send(message);
    }
}

impl<S: Reports> Recording<S> {
    /// Everything sent so far, in order, but of each scope's progress only the latest.
    pub fn drain<E>(&self, deliver: impl FnMut(Message<S>) -> Result<(), E>) -> Result<(), E> {
        Self::deliver(self.0.try_iter().collect(), deliver)
    }

    /// What was sent and not yet drained, as the one call's tree of scopes, from its root.
    pub fn record(&self) -> Recorded<S> {
        let mut calls = self.calls();
        assert_eq!(calls.len(), 1, "one call recorded");
        calls.remove(0).1
    }

    /// What was sent and not yet drained, as each call's root and tree, in the order they started.
    pub fn calls(&self) -> Vec<(S, Recorded<S>)> {
        self.tree().children
    }

    /// What was sent and not yet drained, as lines in the order sent: `open <scope>` and
    /// `close <scope> <ended>`.
    pub fn lines(&self) -> Vec<String>
    where
        S: Debug,
    {
        let mut scopes = HashMap::new();
        let mut lines = Vec::new();
        let Ok(()) = self.drain(|message| {
            match message {
                Message::Opened { id, scope, .. } => {
                    lines.push(format!("open {scope:?}"));
                    scopes.insert(id, scope);
                }
                Message::Closed { id, closed } => {
                    lines.push(format!("close {:?} {:?}", scopes[&id], closed.ended))
                }
                Message::Progress { .. } | Message::Event { .. } => {}
            }
            Ok::<(), Infallible>(())
        });
        lines
    }

    fn tree(&self) -> Recorded<S> {
        let mut records: HashMap<u64, Recorded<S>> = HashMap::new();
        let mut opened: HashMap<u64, Vec<(u64, S)>> = HashMap::new();
        let Ok(()) = self.drain(|message| {
            match message {
                Message::Opened { id, parent, scope } => {
                    opened.entry(parent).or_default().push((id, scope))
                }
                Message::Progress { id, progress } => {
                    records.entry(id).or_default().progress = Some(progress)
                }
                Message::Event { id, event } => records.entry(id).or_default().events.push(event),
                Message::Closed { id, closed } => {
                    records.entry(id).or_default().closed = Some(closed)
                }
            }
            Ok::<(), Infallible>(())
        });
        assemble(0, &mut records, &mut opened)
    }

    fn deliver<E>(
        sent: Vec<Message<S>>,
        mut deliver: impl FnMut(Message<S>) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut latest = HashMap::new();
        for (k, message) in sent.iter().enumerate() {
            if let Message::Progress { id, .. } = message {
                latest.insert(*id, k);
            }
        }
        for (k, message) in sent.into_iter().enumerate() {
            let superseded = matches!(message, Message::Progress { id, .. } if latest[&id] != k);
            if !superseded {
                deliver(message)?;
            }
        }
        Ok(())
    }
}

fn assemble<S: Reports>(
    id: u64,
    records: &mut HashMap<u64, Recorded<S>>,
    opened: &mut HashMap<u64, Vec<(u64, S)>>,
) -> Recorded<S> {
    let mut record = records.remove(&id).unwrap_or_default();
    record.children = opened
        .remove(&id)
        .unwrap_or_default()
        .into_iter()
        .map(|(child, scope)| (scope, assemble(child, records, opened)))
        .collect();
    record
}

impl<V: Reports, S: Nests<V> + Send> Listen<V> for Recorder<S>
where
    S::Event: Send,
{
    fn open(&self, scope: &V) -> Opened<'_, V> {
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        self.send(Message::Opened {
            id,
            parent: self.id,
            scope: S::scope(scope),
        });
        Opened::With(Box::new(Recorder {
            ids: Arc::clone(&self.ids),
            id,
            sender: self.sender.clone(),
        }))
    }
    fn progress(&self, progress: Progress) {
        self.send(Message::Progress {
            id: self.id,
            progress,
        });
    }
    fn hears(&self, _level: Level) -> bool {
        true
    }
    fn event(&self, _level: Level, event: &V::Event) {
        self.send(Message::Event {
            id: self.id,
            event: S::event(event),
        });
    }
    fn closed(&self, closed: Closed) {
        self.send(Message::Closed {
            id: self.id,
            closed,
        });
    }
}

/// Never interrupts; counts how often it is asked.
#[derive(Debug, Default)]
pub struct CountsChecks(AtomicU64);

impl CountsChecks {
    pub fn count(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

impl Interrupt for CountsChecks {
    fn check(&self) -> ControlFlow<Interruption> {
        self.0.fetch_add(1, Ordering::Relaxed);
        ControlFlow::Continue(())
    }
}

/// Never opens a child, so it hears every scope as one; keeps what it heard.
#[derive(Debug, Default)]
pub struct AsOne {
    events: AtomicU64,
    closes: AtomicU64,
    progress: Mutex<Vec<Progress>>,
}

impl AsOne {
    pub fn events(&self) -> u64 {
        self.events.load(Ordering::Relaxed)
    }
    pub fn closes(&self) -> u64 {
        self.closes.load(Ordering::Relaxed)
    }
    /// Every progress heard, in order, as `(done, total)`.
    pub fn progress(&self) -> Vec<(u64, Option<u64>)> {
        let progress = self.progress.lock().unwrap();
        progress.iter().map(|p| (p.done, p.total)).collect()
    }
}

impl<S: Reports> Listen<S> for AsOne {
    fn progress(&self, progress: Progress) {
        self.progress.lock().unwrap().push(progress);
    }
    fn hears(&self, _level: Level) -> bool {
        true
    }
    fn event(&self, _level: Level, _: &S::Event) {
        self.events.fetch_add(1, Ordering::Relaxed);
    }
    fn closed(&self, _: Closed) {
        self.closes.fetch_add(1, Ordering::Relaxed);
    }
}

/// Two steps of a count on a rayon pool of one thread, the second a task still waiting as the first
/// is heard: a callback that yields to rayon runs it on the thread it was called on, as any wait of
/// its own parallel work may. Panics if the call has not ended after ten seconds.
#[cfg(feature = "rayon")]
pub fn count_a_step_inside_a_callback(listener: impl Listen<Named> + Send + 'static) {
    on_a_pool_of_one(move || {
        let _ = inflight::run(inflight::Control::listening(&listener), CALL, |call| {
            let steps = call.count(2, "steps");
            rayon::scope(|tasks| {
                tasks.spawn(|_| steps.advance(1));
                steps.advance(1);
            });
            Ok::<_, Interruption>(())
        });
    });
}

/// Runs `call` on a rayon pool of one thread. Panics if it has not ended after ten seconds.
#[cfg(feature = "rayon")]
pub fn on_a_pool_of_one(call: impl FnOnce() + Send + 'static) {
    let (done, ended) = mpsc::channel();
    std::thread::spawn(move || {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build();
        pool.unwrap().install(call);
        let _ = done.send(());
    });
    let ended = ended.recv_timeout(std::time::Duration::from_secs(10));
    ended.expect("the call hangs in its callback, or panicked");
}
