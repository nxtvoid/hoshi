//! The changes asked of a thread's pull request reach the forge one at a time, in the order
//! they were asked, so the last one asked is the one that holds.

use std::collections::HashMap;
use std::sync::{Condvar, Mutex, MutexGuard};

#[derive(Default)]
pub(crate) struct Turns {
    /// By thread: the next ticket to hand out, and the one being served.
    tickets: Mutex<HashMap<String, (u64, u64)>>,
    served: Condvar,
}

/// Holds the thread's turn until dropped.
pub(crate) struct Turn<'a> {
    turns: &'a Turns,
    thread_id: String,
}

impl Turns {
    fn tickets(&self) -> MutexGuard<'_, HashMap<String, (u64, u64)>> {
        self.tickets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A place in the thread's line.
    pub fn take(&self, thread_id: &str) -> u64 {
        let mut tickets = self.tickets();
        let (next, _) = tickets.entry(thread_id.to_owned()).or_default();
        *next += 1;
        *next - 1
    }

    /// Waits until `ticket` is served.
    pub fn wait(&self, thread_id: &str, ticket: u64) -> Turn<'_> {
        let mut tickets = self.tickets();
        while tickets.get(thread_id).map_or(0, |(_, serving)| *serving) != ticket {
            tickets = self
                .served
                .wait(tickets)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        Turn {
            turns: self,
            thread_id: thread_id.to_owned(),
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut tickets = self.turns.tickets();
        if let Some((next, serving)) = tickets.get_mut(&self.thread_id) {
            *serving += 1;
            if serving == next {
                tickets.remove(&self.thread_id);
            }
        }
        self.turns.served.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::Turns;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn changes_are_served_in_the_order_asked() {
        let turns = Arc::new(Turns::default());
        let served = Arc::new(Mutex::new(Vec::new()));
        let tickets: Vec<u64> = (0..3).map(|_| turns.take("t")).collect();
        let waiting: Vec<_> = tickets
            .into_iter()
            .rev()
            .map(|ticket| {
                let (turns, served) = (turns.clone(), served.clone());
                thread::spawn(move || {
                    let _turn = turns.wait("t", ticket);
                    thread::sleep(Duration::from_millis(5));
                    served.lock().unwrap().push(ticket);
                })
            })
            .collect();
        for waiter in waiting {
            waiter.join().unwrap();
        }
        assert_eq!(*served.lock().unwrap(), [0, 1, 2]);
        assert_eq!(turns.take("t"), 0, "an empty line starts over");
        let _other = turns.wait("u", turns.take("u"));
    }
}
