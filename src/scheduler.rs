//! Keep compiler CPU work and process I/O off the LSP event loop. Each
//! invalidation cancels the previous generation. Even an already queued
//! response must match the current generation before publication.
use crate::{
    check::{Batch, Job, Report},
    workspace::Workspace,
};
use crossbeam_channel::{Receiver, Sender};
use std::{collections::BTreeSet, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::AsyncWriteExt, process::Command, runtime::Runtime, task::JoinHandle, time::timeout,
};

pub type Completion = (u64, Result<Batch, String>);
pub struct Scheduler {
    runtime: Runtime,
    generation: u64,
    cache: Batch,
    // None means rediscover roots. Keep the union of edits until the newest
    // worker commits, including those from generations cancelled mid-flight.
    changed: Option<BTreeSet<PathBuf>>,
    task: Option<JoinHandle<()>>,
    scheduled: bool,
    send: Sender<Completion>,
    pub results: Receiver<Completion>,
}

impl Scheduler {
    pub fn new() -> crate::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("landmark-io")
            .enable_all()
            .build()?;
        let (send, results) = crossbeam_channel::unbounded();
        Ok(Self {
            runtime,
            generation: 0,
            cache: Batch::new(),
            changed: None,
            task: None,
            scheduled: true,
            send,
            results,
        })
    }

    pub fn invalidate(&mut self, file: Option<PathBuf>) {
        match (file, &mut self.changed) {
            (Some(file), Some(paths)) => {
                paths.insert(file);
            }
            _ => self.changed = None,
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.generation += 1;
        self.scheduled = true;
    }

    pub fn launch(&mut self, ws: &Workspace) {
        if !self.scheduled {
            return;
        }
        self.scheduled = false;
        let Some(mut job) = Job::snapshot(ws) else {
            return;
        };
        if let Some(changes) = &self.changed {
            let mut targets = BTreeSet::new();
            for path in changes {
                let mut known = false;
                for (root, graph) in &self.cache {
                    if graph.inputs.contains(path) {
                        targets.insert(root.clone());
                        known = true;
                    }
                }
                if !known {
                    targets.insert(path.clone());
                }
            }
            job.targets = Some(targets);
        }
        let generation = self.generation;
        let send = self.send.clone();
        self.task = Some(self.runtime.spawn(async move {
            let result = match timeout(Duration::from_secs(30), execute(job)).await {
                Ok(result) => result.map_err(|e| e.to_string()),
                Err(_) => Err("Project check exceeded 30 seconds".into()),
            };
            let _ = send.send((generation, result));
        }));
    }
    pub fn pending(&self) -> bool {
        self.task.is_some()
    }

    pub fn accept(&mut self, (generation, result): Completion) -> Option<Result<Report, String>> {
        if generation != self.generation {
            return None;
        }
        self.task.take();
        Some(result.map(|graphs| {
            if let Some(paths) = &self.changed {
                // An entry may now be completely covered by another root.
                // Evict its old diagnostics even if the new worker skipped it.
                self.cache
                    .retain(|_, graph| graph.inputs.is_disjoint(paths));
            } else {
                self.cache.clear();
            }
            self.cache.extend(graphs);
            self.changed = Some(BTreeSet::new());
            let mut report = Report::default();
            for graph in self.cache.values() {
                report.merge(graph);
            }
            report
        }))
    }
}

async fn execute(job: Job) -> crate::Result<Batch> {
    let payload = tokio::task::spawn_blocking(move || serde_json::to_vec(&job)).await??;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--check-snapshot")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().ok_or("Missing worker stdin")?;
    input.write_all(&payload).await?;
    drop(input);
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(format!("Semantic worker exited with {}", output.status).into());
    }
    Ok(tokio::task::spawn_blocking(move || serde_json::from_slice(&output.stdout)).await??)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::issue;

    #[test]
    fn stale_results_and_shared_imports_do_not_poison_the_cache() {
        let mut scheduler = Scheduler::new().unwrap();
        let graph = |name: &str, inputs: &[&str]| {
            let mut report = Report::default();
            report.inputs.extend(inputs.iter().map(PathBuf::from));
            report.diagnostics.insert(
                format!("file:///{name}.lmk").parse().unwrap(),
                vec![issue(Default::default(), "TEST", name)],
            );
            (PathBuf::from(name), report)
        };
        let initial = Batch::from([
            graph("a", &["a", "common"]),
            graph("b", &["b", "common"]),
            graph("c", &["c"]),
        ]);
        scheduler.accept((0, Ok(initial))).unwrap().unwrap();
        scheduler.invalidate(Some("common".into()));
        scheduler.invalidate(Some("a".into()));
        assert!(scheduler.accept((1, Ok(Batch::new()))).is_none());
        let report = scheduler.accept((2, Ok(Batch::new()))).unwrap().unwrap();
        assert_eq!(report.diagnostics.len(), 1);
        assert_eq!(report.diagnostics.values().next().unwrap()[0].message, "c");
        scheduler.invalidate(None);
        let cleared = scheduler.accept((3, Ok(Batch::new()))).unwrap().unwrap();
        assert!(cleared.diagnostics.is_empty());
    }
}
