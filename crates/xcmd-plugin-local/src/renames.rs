//! `renames`: renaming many items of one folder, one after another, in the
//! order the client planned (see `xcmd_core::rename::plan`). Each step is
//! a `rename`: it never replaces an item. An error is a question (try
//! again, skip); a skipped step skips, without asking, the later steps that
//! needed it: those waiting for the name it would have freed, and those
//! renaming its item further.

use std::collections::HashSet;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;

use xcmd_protocol::{ask, Choice, NameRules, Response};

use crate::job::{describe, Answer, Cancelled, Job};
use crate::send;

/// Runs a `renames` request to the end: `progress`, an `item` for each step
/// done, `ask` on errors, and finally `done` or `error`.
pub fn run(id: u64, dir: &str, steps: &[(String, String)], cancel: &AtomicBool, answers: Receiver<Answer>) {
    let mut job = Job::new(id, dir, cancel, answers);
    let dir = job.dir.clone();
    match crate::queue::enter(&mut job, &[&dir]) {
        Ok(slot) => {
            let result = job.rename_all(steps, &crate::name_rules());
            job.finish(result);
            drop(slot);
        }
        Err(cancelled) => job.finish(Err(cancelled)),
    }
}

fn key(rules: &NameRules, name: &str) -> String {
    if rules.case_sensitive {
        name.to_owned()
    } else {
        name.to_lowercase()
    }
}

impl Job<'_> {
    fn rename_all(&mut self, steps: &[(String, String)], rules: &NameRules) -> Result<(), Cancelled> {
        self.total = Some(steps.len() as u64);
        self.progress(true);
        // Names still held by items whose step was skipped, and names whose
        // item never arrived (a skipped step's new names).
        let mut held: HashSet<String> = HashSet::new();
        let mut missing: HashSet<String> = HashSet::new();
        for (name, to) in steps {
            self.check_cancel()?;
            self.current = Some(name.clone());
            self.progress(false);
            let mut skip = missing.contains(&key(rules, name)) || held.contains(&key(rules, to));
            while !skip {
                match crate::rename_in(&self.dir, name, to, rules) {
                    Ok(()) => {
                        send(&Response::Item { id: self.id, name: name.clone(), to: Some(to.clone()) });
                        break;
                    }
                    Err(e) => {
                        let e = if e.kind() == io::ErrorKind::AlreadyExists {
                            io::Error::new(io::ErrorKind::AlreadyExists, format!("“{to}” already exists"))
                        } else {
                            e
                        };
                        let message = format!("Could not rename “{name}” to “{to}”: {}", describe(&e));
                        let choices = vec![Choice::new("retry", "Try again"), Choice::new("skip", "Skip")];
                        if self.ask(ask::ERROR, name, message, choices)? != "retry" {
                            skip = true;
                        }
                    }
                }
            }
            if skip {
                held.insert(key(rules, name));
                missing.insert(key(rules, to));
                self.skipped += 1;
            }
            self.done += 1;
        }
        Ok(())
    }
}
