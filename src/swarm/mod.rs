#![allow(dead_code)]

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock, mpsc};
use tracing::{debug, info, warn};

pub mod agent_runner;
pub mod consensus;
pub mod persona_filter;
pub mod roles;

use crate::config::Config;
use consensus::{ConsensusEntry, ConsensusMemory};
use roles::{AgentRole, RoleTemplate};

/// Unique identifier for an agent in the swarm.
pub type AgentId = String;

/// Status of an agent in the swarm.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum AgentStatus {
    Idle,
    Working {
        task: String,
        started_at: u64,
    },
    Reviewing {
        target_agent: AgentId,
        started_at: u64,
    },
    WaitingForConsensus {
        started_at: u64,
    },
    Error {
        message: String,
    },
    Completed {
        result: String,
    },
}

impl std::fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentStatus::Idle => write!(f, "idle"),
            AgentStatus::Working { task, .. } => write!(f, "working on: {}", task),
            AgentStatus::Reviewing { target_agent, .. } => write!(f, "reviewing {}", target_agent),
            AgentStatus::WaitingForConsensus { .. } => write!(f, "waiting for consensus"),
            AgentStatus::Error { message } => write!(f, "error: {}", message),
            AgentStatus::Completed { result } => write!(f, "completed: {}", result),
        }
    }
}

/// A single agent in the swarm.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmAgent {
    pub id: AgentId,
    pub name: String,
    pub role: AgentRole,
    pub status: AgentStatus,
    pub cycles_completed: usize,
    pub errors_count: usize,
    pub success_rate: f64,
    pub last_activity: Option<String>,
    pub model: String,
}

/// Event types for inter-agent communication.
#[derive(Debug, Clone)]
pub enum SwarmEvent {
    /// An agent completed work and wants consensus.
    WorkCompleted {
        agent_id: AgentId,
        task: String,
        result: String,
    },
    /// An agent is requesting review from another agent.
    ReviewRequested {
        from_agent: AgentId,
        to_agent: AgentId,
        content: String,
        entry_id: String,
    },
    /// A review was completed.
    ReviewCompleted {
        reviewer: AgentId,
        target_agent: AgentId,
        approval: bool,
        feedback: String,
        entry_id: String,
    },
    /// Consensus was reached on an entry.
    ConsensusReached {
        entry_id: String,
        approved_by: Vec<AgentId>,
    },
    /// An agent encountered an error.
    AgentError { agent_id: AgentId, error: String },
    /// A heartbeat from an agent.
    Heartbeat { agent_id: AgentId, timestamp: u64 },
    /// An agent is actively working on a task (progress update).
    AgentActivity { agent_id: AgentId, activity: String },
    /// An agent is calling a tool.
    AgentToolCall {
        agent_id: AgentId,
        tool_name: String,
        args: String,
    },
    /// An agent received a tool result.
    AgentToolResult {
        agent_id: AgentId,
        tool_name: String,
        result: String,
        success: bool,
    },
    /// An agent produced an intermediate result/thought.
    AgentThinking { agent_id: AgentId, thought: String },
    /// Real-time streaming chunk from an agent's LLM response.
    AgentChunk {
        agent_id: AgentId,
        agent_name: String,
        role: String,
        chunk: String,
        is_final: bool,
    },
    /// Shutdown signal.
    Shutdown,
}

/// Configuration for swarm mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_max_agents")]
    pub max_agents: usize,
    #[serde(default = "default_consensus_required")]
    pub consensus_required: bool,
    #[serde(default = "default_consensus_mode")]
    pub consensus_mode: String,
    #[serde(default = "default_cycle_limit")]
    pub cycle_limit: usize,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default = "default_auto_spawn")]
    pub auto_spawn: bool,
}

fn default_max_agents() -> usize {
    8
}
fn default_consensus_required() -> bool {
    true
}
fn default_consensus_mode() -> String {
    "majority".to_string()
}
fn default_cycle_limit() -> usize {
    50
}
fn default_auto_spawn() -> bool {
    false
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_agents: 8,
            consensus_required: true,
            consensus_mode: "majority".to_string(),
            cycle_limit: 50,
            roles: vec![
                "architect".to_string(),
                "implementer".to_string(),
                "reviewer".to_string(),
                "tester".to_string(),
            ],
            auto_spawn: false,
        }
    }
}

/// The swarm engine manages multiple agents working together.
pub struct SwarmEngine {
    config: SwarmConfig,
    agents: Arc<RwLock<HashMap<AgentId, SwarmAgent>>>,
    runners: Arc<RwLock<HashMap<AgentId, Arc<agent_runner::AgentRunner>>>>,
    consensus: Arc<Mutex<ConsensusMemory>>,
    event_tx: mpsc::UnboundedSender<SwarmEvent>,
    event_rx: Arc<Mutex<mpsc::UnboundedReceiver<SwarmEvent>>>,
    /// Broadcast channel for TUI to subscribe to swarm activity
    broadcast_tx: tokio::sync::broadcast::Sender<SwarmEvent>,
    running: Arc<RwLock<bool>>,
    cycle_count: Arc<RwLock<usize>>,
    seed_prompt: Arc<RwLock<String>>,
    /// The loop of the current run, if one was started.
    run: Mutex<Option<Run>>,
    /// The agents' tasks and reviews in flight, so a stop can end them.
    jobs: Jobs,
    /// Pause between the agents' first requests, so they do not all reach
    /// the provider at the same moment.
    start_stagger: std::time::Duration,
}

type Jobs = Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>;

fn abort_jobs(jobs: &Jobs) {
    for job in jobs.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        job.abort();
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// How often a rejected piece of work is sent back to its author.
const MAX_REVISIONS: usize = 2;

/// A started loop.
struct Run {
    stop: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl Run {
    /// Tell the loop to end and wait until it has.
    async fn finish(self) {
        let _ = self.stop.send(true);
        let mut handle = self.handle;
        if tokio::time::timeout(std::time::Duration::from_secs(5), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
        }
    }
}

/// What an agent's finished job was.
enum JobDone {
    Work,
    Review {
        entry_id: String,
        reviewer: AgentId,
        failed: bool,
    },
}

/// Reports a job as done when it ends, however it ends: the loop counts
/// jobs in flight to know when the swarm has finished, and a job that
/// panicked must not leave it waiting.
struct ReportDone {
    done: mpsc::UnboundedSender<JobDone>,
    report: Option<JobDone>,
}

impl ReportDone {
    fn will_report(&mut self, report: JobDone) {
        self.report = Some(report);
    }
}

impl Drop for ReportDone {
    fn drop(&mut self) {
        if let Some(report) = self.report.take() {
            let _ = self.done.send(report);
        }
    }
}

/// The first task of an agent, by role.
fn initial_task(role: &str, seed: &str) -> String {
    match role {
        "Architect" => format!("Design the system architecture for: {seed}"),
        "Implementer" => format!("Implement the core functionality for: {seed}"),
        "Reviewer" => {
            format!("Review the approach for: {seed}. What are the risks and improvements needed?")
        }
        "Tester" => format!("Design test cases and verify requirements for: {seed}"),
        "DevOps" => format!("Design deployment and CI/CD strategy for: {seed}"),
        "Security" => format!("Perform security audit of the design for: {seed}"),
        "Documentation" => format!("Write documentation outline for: {seed}"),
        "Project Manager" => {
            format!("Break down the project into tasks and milestones for: {seed}")
        }
        _ => format!("Analyze and provide insights on: {seed}"),
    }
}

/// The state of one run of the swarm: it reads the agents' events, has
/// finished work reviewed, counts the votes, sends rejected work back, and
/// ends when nothing is left to do.
struct SwarmLoop {
    config: SwarmConfig,
    agents: Arc<RwLock<HashMap<AgentId, SwarmAgent>>>,
    runners: HashMap<AgentId, Arc<agent_runner::AgentRunner>>,
    consensus: Arc<Mutex<ConsensusMemory>>,
    event_tx: mpsc::UnboundedSender<SwarmEvent>,
    broadcast_tx: tokio::sync::broadcast::Sender<SwarmEvent>,
    done_tx: mpsc::UnboundedSender<JobDone>,
    jobs: Jobs,
    cycle_count: Arc<RwLock<usize>>,
    /// Tasks and reviews started and not yet reported done.
    outstanding: usize,
    /// How often each agent's work has been sent back to it.
    revisions: HashMap<AgentId, usize>,
    /// What a reviewer was doing before it was asked to review.
    before_review: HashMap<AgentId, AgentStatus>,
    /// Reviews each agent has in flight. One agent often reviews several
    /// pieces of work at once; it is "reviewing" until the last one ends.
    reviews_in_flight: HashMap<AgentId, usize>,
}

impl SwarmLoop {
    fn track(&self, job: tokio::task::AbortHandle) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.retain(|job| !job.is_finished());
        jobs.push(job);
    }

    /// Give `agent_id` a task.
    fn spawn_work(&mut self, agent_id: AgentId, task: String, delay: std::time::Duration) {
        let Some(runner) = self.runners.get(&agent_id).cloned() else {
            return;
        };
        let agents = self.agents.clone();
        let report = ReportDone {
            done: self.done_tx.clone(),
            report: Some(JobDone::Work),
        };
        self.outstanding += 1;
        let job = tokio::spawn(async move {
            let _report = report;
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            // The runner reports the result, or the failure, as an event.
            if let Err(e) = runner.execute_task(&task, &agents, &agent_id).await {
                warn!("🐝 Agent {} failed its task: {}", agent_id, e);
            }
        });
        self.track(job.abort_handle());
    }

    /// Have `reviewer` review an entry.
    fn spawn_review(
        &mut self,
        reviewer: AgentId,
        target: AgentId,
        task: String,
        content: String,
        entry_id: String,
    ) {
        let Some(runner) = self.runners.get(&reviewer).cloned() else {
            return;
        };
        let events = self.event_tx.clone();
        let report = ReportDone {
            done: self.done_tx.clone(),
            report: Some(JobDone::Review {
                entry_id: entry_id.clone(),
                reviewer: reviewer.clone(),
                failed: true,
            }),
        };
        self.outstanding += 1;
        *self.reviews_in_flight.entry(reviewer.clone()).or_default() += 1;
        let job = tokio::spawn(async move {
            let mut report = report;
            match runner.review_work(&target, &task, &content).await {
                Ok((approval, feedback)) => {
                    let _ = events.send(SwarmEvent::ReviewCompleted {
                        reviewer: reviewer.clone(),
                        target_agent: target,
                        approval,
                        feedback,
                        entry_id: entry_id.clone(),
                    });
                    report.will_report(JobDone::Review {
                        entry_id,
                        reviewer,
                        failed: false,
                    });
                }
                Err(e) => {
                    let _ = events.send(SwarmEvent::AgentError {
                        agent_id: reviewer,
                        error: format!("Review of {target} failed: {e}"),
                    });
                }
            }
        });
        self.track(job.abort_handle());
    }

    /// Who reviews `author`'s work: the agents with the Reviewer role, or,
    /// when there is no other one (the reviewer's own work, a swarm
    /// without that role), one peer. `leader_decides` asks one agent.
    async fn reviewers_for(&self, author: &AgentId) -> Vec<AgentId> {
        let agents = self.agents.read().await;
        let mut others: Vec<&SwarmAgent> = agents
            .values()
            .filter(|agent| agent.id != *author && self.runners.contains_key(&agent.id))
            .collect();
        others.sort_by(|a, b| a.id.cmp(&b.id));
        let mut reviewers: Vec<AgentId> = others
            .iter()
            .filter(|agent| agent.role.name == "Reviewer")
            .map(|agent| agent.id.clone())
            .collect();
        if reviewers.is_empty() {
            reviewers.extend(others.first().map(|agent| agent.id.clone()));
        }
        if self.config.consensus_mode == "leader_decides" {
            reviewers.truncate(1);
        }
        reviewers
    }

    /// Put a reviewer back to what it was doing.
    async fn restore_after_review(&mut self, reviewer: &AgentId) {
        let Some(before) = self.before_review.remove(reviewer) else {
            return;
        };
        if let Some(agent) = self.agents.write().await.get_mut(reviewer)
            && matches!(agent.status, AgentStatus::Reviewing { .. })
        {
            agent.status = before;
        }
    }

    /// The author of a decided entry stops waiting for the decision. It
    /// may be reviewing someone else's work at this moment; then what it
    /// goes back to afterwards is changed.
    async fn author_stops_waiting(&mut self, author: &AgentId, status: AgentStatus, note: String) {
        let mut agents = self.agents.write().await;
        let Some(agent) = agents.get_mut(author) else {
            return;
        };
        if matches!(agent.status, AgentStatus::WaitingForConsensus { .. }) {
            agent.status = status;
        } else if let Some(before) = self.before_review.get_mut(author)
            && matches!(before, AgentStatus::WaitingForConsensus { .. })
        {
            *before = status;
        }
        agent.last_activity = Some(note);
    }

    /// An entry was approved or rejected.
    async fn settle(&mut self, entry_id: &str, status: consensus::EntryStatus) {
        let Some(entry) = self.consensus.lock().await.entry(entry_id).cloned() else {
            return;
        };
        match status {
            consensus::EntryStatus::Approved => {
                let _ = self.event_tx.send(SwarmEvent::ConsensusReached {
                    entry_id: entry_id.to_string(),
                    approved_by: entry.approvals.clone(),
                });
                self.author_stops_waiting(
                    &entry.author,
                    AgentStatus::Completed {
                        result: entry.content.clone(),
                    },
                    format!("Approved: {}", entry.task),
                )
                .await;
            }
            consensus::EntryStatus::Rejected => {
                let feedback = entry.feedback.join("\n");
                let sent_back = self.revisions.entry(entry.author.clone()).or_default();
                let revise = *sent_back < MAX_REVISIONS && self.runners.contains_key(&entry.author);
                if revise {
                    *sent_back += 1;
                    info!("🐝 Sending rejected work back to {}", entry.author);
                    let task = format!(
                        "Your work on this task was reviewed and not accepted.\n\n\
                         Task: {}\n\nReviewer feedback:\n{}\n\n\
                         Revise your work to address the feedback.",
                        entry.task,
                        if feedback.is_empty() {
                            "(none given)"
                        } else {
                            &feedback
                        }
                    );
                    self.spawn_work(entry.author.clone(), task, std::time::Duration::ZERO);
                } else {
                    self.author_stops_waiting(
                        &entry.author,
                        AgentStatus::Idle,
                        format!("Rejected: {}", entry.task),
                    )
                    .await;
                }
            }
            consensus::EntryStatus::Pending => {}
        }
    }

    /// Handle one event. Returns why the swarm should stop, if it should.
    async fn on_event(&mut self, event: SwarmEvent) -> Option<&'static str> {
        // Subscribers (the TUI, the API) see everything.
        let _ = self.broadcast_tx.send(event.clone());

        match event {
            SwarmEvent::WorkCompleted {
                agent_id,
                task,
                result,
            } => {
                debug!("Agent {} completed work on: {}", agent_id, task);
                let cycles = {
                    let mut count = self.cycle_count.write().await;
                    *count += 1;
                    *count
                };
                let limit_reached = cycles >= self.config.cycle_limit;
                let reviewers = if self.config.consensus_required && !limit_reached {
                    self.reviewers_for(&agent_id).await
                } else {
                    Vec::new()
                };

                let entry_id = format!("entry-{}", uuid::Uuid::new_v4());
                self.consensus.lock().await.add_entry(ConsensusEntry {
                    id: entry_id.clone(),
                    author: agent_id.clone(),
                    task: task.clone(),
                    content: result.clone(),
                    approvals: vec![],
                    rejections: vec![],
                    // Without the consensus requirement work stands as given.
                    status: if self.config.consensus_required {
                        consensus::EntryStatus::Pending
                    } else {
                        consensus::EntryStatus::Approved
                    },
                    timestamp: unix_now(),
                    reviewers: reviewers.clone(),
                    feedback: vec![],
                });

                if let Some(agent) = self.agents.write().await.get_mut(&agent_id) {
                    if !reviewers.is_empty() {
                        agent.status = AgentStatus::WaitingForConsensus {
                            started_at: unix_now(),
                        };
                    }
                    agent.success_rate = agent.cycles_completed as f64
                        / (agent.cycles_completed + agent.errors_count).max(1) as f64;
                    agent.last_activity = Some(format!("Completed: {}", task));
                }

                if limit_reached {
                    info!(
                        "🐝 Swarm cycle limit ({}) reached, stopping",
                        self.config.cycle_limit
                    );
                    return Some("the cycle limit was reached");
                }

                for reviewer in reviewers {
                    info!("🐝 Assigning review of {} to {}", agent_id, reviewer);
                    let _ = self.event_tx.send(SwarmEvent::ReviewRequested {
                        from_agent: agent_id.clone(),
                        to_agent: reviewer.clone(),
                        content: result.clone(),
                        entry_id: entry_id.clone(),
                    });
                    self.spawn_review(
                        reviewer,
                        agent_id.clone(),
                        task.clone(),
                        result.clone(),
                        entry_id.clone(),
                    );
                }
            }

            SwarmEvent::ReviewRequested {
                from_agent,
                to_agent,
                ..
            } => {
                debug!("Review requested from {} to {}", from_agent, to_agent);
                if let Some(agent) = self.agents.write().await.get_mut(&to_agent) {
                    if !matches!(agent.status, AgentStatus::Reviewing { .. }) {
                        self.before_review
                            .insert(to_agent.clone(), agent.status.clone());
                    }
                    agent.status = AgentStatus::Reviewing {
                        target_agent: from_agent.clone(),
                        started_at: unix_now(),
                    };
                    agent.last_activity = Some(format!("Reviewing {}'s work", from_agent));
                }
            }

            SwarmEvent::ReviewCompleted {
                reviewer,
                target_agent,
                approval,
                feedback,
                entry_id,
            } => {
                debug!(
                    "Review completed by {} for {}: approved={}",
                    reviewer, target_agent, approval
                );
                // A review of ours is put back when its job reports done;
                // one a host reported has no job.
                if !self.reviews_in_flight.contains_key(&reviewer) {
                    self.restore_after_review(&reviewer).await;
                }
                if let Some(agent) = self.agents.write().await.get_mut(&reviewer) {
                    agent.last_activity = Some(format!(
                        "Reviewed {}: {}",
                        target_agent,
                        if approval { "approved" } else { "rejected" }
                    ));
                }
                let decided = self
                    .consensus
                    .lock()
                    .await
                    .vote(&entry_id, &reviewer, approval, &feedback);
                if let Some(status) = decided {
                    self.settle(&entry_id, status).await;
                }
            }

            SwarmEvent::AgentError { agent_id, error } => {
                warn!("Agent {} error: {}", agent_id, error);
                if let Some(agent) = self.agents.write().await.get_mut(&agent_id) {
                    agent.status = AgentStatus::Error {
                        message: error.clone(),
                    };
                    agent.errors_count += 1;
                    agent.success_rate = agent.cycles_completed as f64
                        / (agent.cycles_completed + agent.errors_count).max(1) as f64;
                    agent.last_activity = Some(format!("Error: {}", error));
                }
            }

            SwarmEvent::Shutdown => {
                info!("🐝 Swarm shutdown requested");
                return Some("a shutdown was requested");
            }

            // Nothing to keep: subscribers have them already.
            SwarmEvent::Heartbeat { .. }
            | SwarmEvent::ConsensusReached { .. }
            | SwarmEvent::AgentActivity { .. }
            | SwarmEvent::AgentToolCall { .. }
            | SwarmEvent::AgentToolResult { .. }
            | SwarmEvent::AgentThinking { .. }
            | SwarmEvent::AgentChunk { .. } => {}
        }
        None
    }

    /// A task or a review has ended.
    async fn on_done(&mut self, done: JobDone) {
        self.outstanding = self.outstanding.saturating_sub(1);
        let JobDone::Review {
            entry_id,
            reviewer,
            failed,
        } = done
        else {
            return;
        };
        let left = self
            .reviews_in_flight
            .get(&reviewer)
            .map_or(0, |count| count.saturating_sub(1));
        if left == 0 {
            self.reviews_in_flight.remove(&reviewer);
            self.restore_after_review(&reviewer).await;
        } else {
            self.reviews_in_flight.insert(reviewer.clone(), left);
        }
        if !failed {
            return;
        }
        // The entry is decided by the reviewers that are left.
        let (decided, author_waits) = {
            let mut consensus = self.consensus.lock().await;
            let decided = consensus.withdraw(&entry_id, &reviewer);
            let nobody_left = consensus
                .entry(&entry_id)
                .is_some_and(|entry| entry.reviewers.is_empty());
            (
                decided,
                nobody_left
                    .then(|| consensus.entry(&entry_id).map(|e| e.author.clone()))
                    .flatten(),
            )
        };
        if let Some(status) = decided {
            self.settle(&entry_id, status).await;
        } else if let Some(author) = author_waits {
            // Nobody could review it: the work stays undecided.
            self.author_stops_waiting(
                &author,
                AgentStatus::Idle,
                "Work was not reviewed: the review failed".to_string(),
            )
            .await;
        }
    }

    async fn run(
        mut self,
        mut stop: tokio::sync::watch::Receiver<bool>,
        event_rx: Arc<Mutex<mpsc::UnboundedReceiver<SwarmEvent>>>,
        mut done_rx: mpsc::UnboundedReceiver<JobDone>,
        running: Arc<RwLock<bool>>,
    ) {
        let mut events = event_rx.lock().await;
        let reason = loop {
            if self.outstanding == 0 && events.is_empty() && done_rx.is_empty() {
                break "all work is done";
            }
            tokio::select! {
                // A job sends its events before it reports itself done, so
                // events go first: the last result is never left unread.
                biased;
                _ = stop.changed() => break "it was stopped",
                event = events.recv() => match event {
                    Some(event) => {
                        if let Some(reason) = self.on_event(event).await {
                            break reason;
                        }
                    }
                    None => break "the event channel closed",
                },
                Some(done) = done_rx.recv() => self.on_done(done).await,
            }
        };

        // Nothing keeps working, and nothing claims to.
        abort_jobs(&self.jobs);
        for agent in self.agents.write().await.values_mut() {
            if matches!(
                agent.status,
                AgentStatus::Working { .. }
                    | AgentStatus::Reviewing { .. }
                    | AgentStatus::WaitingForConsensus { .. }
            ) {
                agent.status = AgentStatus::Idle;
            }
        }
        *running.write().await = false;
        let _ = self.broadcast_tx.send(SwarmEvent::Shutdown);
        info!("🐝 Swarm loop ended: {reason}");
    }
}

impl Drop for SwarmEngine {
    /// An engine that is replaced or dropped takes its agents with it;
    /// they would go on calling the model with nobody listening.
    fn drop(&mut self) {
        if let Some(run) = self.run.get_mut().take() {
            let _ = run.stop.send(true);
            run.handle.abort();
        }
        abort_jobs(&self.jobs);
    }
}

impl SwarmEngine {
    /// Create a new swarm engine with the given configuration.
    pub fn new(config: SwarmConfig) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (broadcast_tx, _broadcast_rx) = tokio::sync::broadcast::channel(256);
        let consensus = ConsensusMemory::new(&config.consensus_mode);

        Self {
            config,
            agents: Arc::new(RwLock::new(HashMap::new())),
            runners: Arc::new(RwLock::new(HashMap::new())),
            consensus: Arc::new(Mutex::new(consensus)),
            event_tx,
            event_rx: Arc::new(Mutex::new(event_rx)),
            broadcast_tx,
            running: Arc::new(RwLock::new(false)),
            cycle_count: Arc::new(RwLock::new(0)),
            seed_prompt: Arc::new(RwLock::new(String::new())),
            run: Mutex::new(None),
            jobs: Jobs::default(),
            start_stagger: std::time::Duration::from_secs(2),
        }
    }

    /// Initialize the swarm with a seed prompt and spawn initial agents.
    pub async fn init(&self, seed_prompt: &str, global_config: &Config) -> Result<()> {
        let provider = agent_runner::build_agent_provider(global_config)?;
        self.init_with_provider(seed_prompt, global_config, provider)
            .await
    }

    /// `init` with the provider the agents talk to given.
    async fn init_with_provider(
        &self,
        seed_prompt: &str,
        global_config: &Config,
        provider: crate::providers::Provider,
    ) -> Result<()> {
        // A swarm that is running is ended first: its agents belong to the
        // old prompt.
        self.stop().await?;
        self.consensus.lock().await.clear();
        *self.cycle_count.write().await = 0;

        info!(
            "🐝 Initializing swarm with prompt: {}",
            seed_prompt.chars().take(60).collect::<String>()
        );

        *self.seed_prompt.write().await = seed_prompt.to_string();

        // Clear any existing agents and runners
        self.agents.write().await.clear();
        self.runners.write().await.clear();

        // Spawn agents for each configured role
        for (i, role_name) in self.config.roles.iter().enumerate() {
            if i >= self.config.max_agents {
                warn!(
                    "Max agents ({}) reached, skipping remaining roles",
                    self.config.max_agents
                );
                break;
            }

            let role = RoleTemplate::get(role_name).unwrap_or_else(RoleTemplate::default_role);
            let agent_id = format!("{}-{}", role.short_name(), i + 1);
            let model = global_config.default_model.clone();

            let agent = SwarmAgent {
                id: agent_id.clone(),
                name: format!("{} {}", role.name(), i + 1),
                role: role.to_agent_role(),
                status: AgentStatus::Idle,
                cycles_completed: 0,
                errors_count: 0,
                success_rate: 1.0,
                last_activity: None,
                model: model.clone(),
            };

            // Build system prompt from role + seed
            let system_prompt = format!(
                "{}\n\nYou are part of a multi-agent swarm working on: {}\n\
                 You have access to tools. When you need to use a tool, output it as: TOOL:<tool_name> <args> or TOOL.<tool_name> <args>\n\
                 Be concise and direct. Focus on your specific role.",
                role.to_agent_role().system_prompt_addendum,
                seed_prompt
            );

            let runner = Arc::new(agent_runner::AgentRunner::new(
                agent_id.clone(),
                provider.clone(),
                model,
                self.event_tx.clone(),
                &system_prompt,
            ));

            self.agents.write().await.insert(agent_id.clone(), agent);
            self.runners.write().await.insert(agent_id, runner);
            info!("  ✓ Spawned agent: {}", role.name());
        }

        info!(
            "🐝 Swarm initialized with {} agents",
            self.agents.read().await.len()
        );
        Ok(())
    }

    /// Start the swarm: every agent gets its first task, finished work is
    /// reviewed and voted on, rejected work goes back to its author (at
    /// most [`MAX_REVISIONS`] times), and the swarm ends by itself when
    /// nothing is left to do or the cycle limit is reached.
    ///
    /// Starting a running swarm does nothing. Starting one that has ended
    /// runs it again from the first tasks.
    pub async fn start(&self) -> Result<()> {
        let mut run = self.run.lock().await;
        if *self.running.read().await {
            return Ok(());
        }
        // The loop of an earlier run has ended, or is about to.
        if let Some(earlier) = run.take() {
            earlier.finish().await;
        }
        abort_jobs(&self.jobs);

        let runners = self.runners.read().await.clone();
        if runners.is_empty() {
            anyhow::bail!("The swarm has no agents: initialize it with a prompt first");
        }

        // Whatever the last run left unread is not for this one.
        {
            let mut events = self.event_rx.lock().await;
            while events.try_recv().is_ok() {}
        }
        *self.cycle_count.write().await = 0;
        *self.running.write().await = true;
        info!("🐝 Swarm loop starting...");

        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let mut swarm_loop = SwarmLoop {
            config: self.config.clone(),
            agents: self.agents.clone(),
            runners,
            consensus: self.consensus.clone(),
            event_tx: self.event_tx.clone(),
            broadcast_tx: self.broadcast_tx.clone(),
            done_tx,
            jobs: self.jobs.clone(),
            cycle_count: self.cycle_count.clone(),
            outstanding: 0,
            revisions: HashMap::new(),
            before_review: HashMap::new(),
            reviews_in_flight: HashMap::new(),
        };

        let seed = self.seed_prompt.read().await.clone();
        let mut first_tasks: Vec<(AgentId, String)> = {
            let agents = self.agents.read().await;
            swarm_loop
                .runners
                .keys()
                .map(|id| {
                    let task = agents
                        .get(id)
                        .map(|agent| initial_task(&agent.role.name, &seed))
                        .unwrap_or_else(|| seed.clone());
                    (id.clone(), task)
                })
                .collect()
        };
        first_tasks.sort();
        for (index, (agent_id, task)) in first_tasks.into_iter().enumerate() {
            swarm_loop.spawn_work(agent_id, task, self.start_stagger * index as u32);
        }

        let handle = tokio::spawn(swarm_loop.run(
            stop_rx,
            self.event_rx.clone(),
            done_rx,
            self.running.clone(),
        ));
        *run = Some(Run { stop, handle });
        Ok(())
    }

    /// Stop the swarm: the loop ends, and so do the agents' tasks and
    /// reviews in flight. Returns once they have.
    pub async fn stop(&self) -> Result<()> {
        info!("🐝 Stopping swarm...");
        let run = self.run.lock().await.take();
        if let Some(run) = run {
            run.finish().await;
        }
        abort_jobs(&self.jobs);
        *self.running.write().await = false;

        // Set all agents to idle
        for agent in self.agents.write().await.values_mut() {
            agent.status = AgentStatus::Idle;
        }

        Ok(())
    }

    /// Get a snapshot of all agents.
    pub async fn agent_snapshot(&self) -> Vec<SwarmAgent> {
        self.agents.read().await.values().cloned().collect()
    }

    /// Get the consensus memory contents.
    pub async fn consensus_snapshot(&self) -> Vec<ConsensusEntry> {
        self.consensus.lock().await.entries()
    }

    /// Get swarm status summary.
    pub async fn status(&self) -> SwarmStatus {
        let agents = self.agents.read().await;
        let total = agents.len();
        let working = agents
            .values()
            .filter(|a| matches!(a.status, AgentStatus::Working { .. }))
            .count();
        let idle = agents
            .values()
            .filter(|a| matches!(a.status, AgentStatus::Idle))
            .count();
        let errors = agents
            .values()
            .filter(|a| matches!(a.status, AgentStatus::Error { .. }))
            .count();
        let cycles = *self.cycle_count.read().await;
        let running = *self.running.read().await;

        SwarmStatus {
            running,
            total_agents: total,
            working_agents: working,
            idle_agents: idle,
            error_agents: errors,
            cycles_completed: cycles,
            cycle_limit: self.config.cycle_limit,
            consensus_entries: self.consensus.lock().await.entry_count(),
        }
    }

    /// The prompt the swarm was initialized with.
    pub async fn seed(&self) -> String {
        self.seed_prompt.read().await.clone()
    }

    /// The configuration the swarm was built with.
    pub fn config(&self) -> &SwarmConfig {
        &self.config
    }

    /// Subscribe to swarm activity events for real-time TUI updates.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SwarmEvent> {
        self.broadcast_tx.subscribe()
    }

    /// Send an event into the swarm.
    pub fn send_event(&self, event: SwarmEvent) -> Result<()> {
        self.event_tx
            .send(event)
            .context("Swarm event channel closed")?;
        Ok(())
    }

    /// Check if the swarm is running.
    pub async fn is_running(&self) -> bool {
        *self.running.read().await
    }
}

/// Summary status of the swarm.
#[derive(Debug, Clone, Serialize)]
pub struct SwarmStatus {
    pub running: bool,
    pub total_agents: usize,
    pub working_agents: usize,
    pub idle_agents: usize,
    pub error_agents: usize,
    pub cycles_completed: usize,
    pub cycle_limit: usize,
    pub consensus_entries: usize,
}

impl std::fmt::Display for SwarmStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "🐝 Swarm Status")?;
        writeln!(f, "  Running: {}", if self.running { "✅" } else { "⏹️" })?;
        writeln!(
            f,
            "  Agents: {} total, {} working, {} idle, {} errors",
            self.total_agents, self.working_agents, self.idle_agents, self.error_agents
        )?;
        writeln!(
            f,
            "  Cycles: {}/{}",
            self.cycles_completed, self.cycle_limit
        )?;
        writeln!(f, "  Consensus entries: {}", self.consensus_entries)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// What the stand-in model says to a request body: `Ok(text)`, or
    /// `Err(status line)`.
    type Script = Arc<dyn Fn(&str) -> std::result::Result<String, &'static str> + Send + Sync>;

    struct MockModel {
        provider: crate::providers::Provider,
        tasks: Arc<AtomicUsize>,
        reviews: Arc<AtomicUsize>,
    }

    fn is_review(body: &str) -> bool {
        body.contains("Review the following work from agent")
    }

    /// An OpenAI-compatible model on a local port. No test here may reach
    /// a real provider.
    fn mock_model(script: Script) -> MockModel {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let tasks = Arc::new(AtomicUsize::new(0));
        let reviews = Arc::new(AtomicUsize::new(0));
        let (task_count, review_count) = (tasks.clone(), reviews.clone());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let script = script.clone();
                let (task_count, review_count) = (task_count.clone(), review_count.clone());
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let body = loop {
                        let Ok(n) = stream.read(&mut chunk) else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")?
                                    .trim()
                                    .parse::<usize>()
                                    .ok()
                            })
                            .unwrap_or(0);
                        if body.len() >= length {
                            break body.to_string();
                        }
                    };
                    if is_review(&body) {
                        review_count.fetch_add(1, Ordering::SeqCst);
                    } else {
                        task_count.fetch_add(1, Ordering::SeqCst);
                    }
                    let (status, kind, payload) = match script(&body) {
                        Err(status) => (status, "application/json", "{}".to_string()),
                        Ok(text) if body.contains("\"stream\":true") => {
                            let delta = serde_json::json!({"choices": [{"index": 0,
                                "delta": {"content": text}, "finish_reason": null}]});
                            let last = serde_json::json!({"choices": [{"index": 0,
                                "delta": {}, "finish_reason": "stop"}]});
                            (
                                "200 OK",
                                "text/event-stream",
                                format!("data: {delta}\n\ndata: {last}\n\ndata: [DONE]\n\n"),
                            )
                        }
                        Ok(text) => (
                            "200 OK",
                            "application/json",
                            serde_json::json!({"id": "mock", "object": "chat.completion",
                                "model": "mock", "choices": [{"index": 0, "finish_reason": "stop",
                                "message": {"role": "assistant", "content": text}}]})
                            .to_string(),
                        ),
                    };
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        )
                        .as_bytes(),
                    );
                });
            }
        });
        MockModel {
            provider: crate::providers::Provider::new_without_cache(
                "mock".to_string(),
                format!("http://{addr}/v1"),
                "test".to_string(),
                crate::config::ProviderKind::OpenAiCompatible,
                HashMap::new(),
            ),
            tasks,
            reviews,
        }
    }

    /// Approves everything.
    fn agreeable() -> Script {
        Arc::new(|body| {
            Ok(if is_review(body) {
                "APPROVED: good".to_string()
            } else {
                "Here is my work.".to_string()
            })
        })
    }

    async fn swarm(config: SwarmConfig, model: &MockModel) -> SwarmEngine {
        let mut engine = SwarmEngine::new(config);
        engine.start_stagger = std::time::Duration::from_millis(5);
        engine
            .init_with_provider(
                "Build a REST API",
                &crate::config::Config::default(),
                model.provider.clone(),
            )
            .await
            .unwrap();
        engine
    }

    async fn until_it_ends(engine: &SwarmEngine) {
        for _ in 0..600 {
            if !engine.is_running().await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the swarm never ended: {}", engine.status().await);
    }

    fn statuses(entries: &[ConsensusEntry], status: consensus::EntryStatus) -> usize {
        entries.iter().filter(|e| e.status == status).count()
    }

    #[tokio::test]
    async fn test_swarm_init() {
        let model = mock_model(agreeable());
        let engine = swarm(SwarmConfig::default(), &model).await;

        let agents = engine.agent_snapshot().await;
        assert_eq!(agents.len(), 4); // Default roles
        assert!(!engine.is_running().await);
        // Nothing is asked of the model before the start.
        assert_eq!(model.tasks.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn work_is_reviewed_voted_on_and_the_swarm_ends_by_itself() {
        let model = mock_model(agreeable());
        let engine = swarm(SwarmConfig::default(), &model).await;
        let mut events = engine.subscribe();

        engine.start().await.unwrap();
        assert!(engine.is_running().await);
        until_it_ends(&engine).await;

        let entries = engine.consensus_snapshot().await;
        assert_eq!(entries.len(), 4, "one piece of work per agent");
        assert_eq!(statuses(&entries, consensus::EntryStatus::Approved), 4);
        for entry in &entries {
            // Approved by a reviewer, never by its own author.
            assert_eq!(entry.approvals.len(), 1, "{entry:?}");
            assert_ne!(entry.approvals[0], entry.author);
            if entry.author == "reviewer-3" {
                // The reviewer's own work goes to a peer.
                assert_eq!(entry.reviewers, vec!["architect-1"]);
            } else {
                assert_eq!(entry.reviewers, vec!["reviewer-3"]);
            }
        }
        assert_eq!(model.tasks.load(Ordering::SeqCst), 4);
        assert_eq!(model.reviews.load(Ordering::SeqCst), 4);

        let status = engine.status().await;
        assert_eq!(status.cycles_completed, 4);
        assert_eq!(status.working_agents, 0);
        for agent in engine.agent_snapshot().await {
            assert!(
                matches!(agent.status, AgentStatus::Completed { .. }),
                "{}: {}",
                agent.id,
                agent.status
            );
            assert_eq!(agent.cycles_completed, 1, "counted once");
            assert_eq!(agent.errors_count, 0);
        }

        let (mut agreed, mut ended) = (0, false);
        while let Ok(event) = events.try_recv() {
            match event {
                SwarmEvent::ConsensusReached { .. } => agreed += 1,
                SwarmEvent::Shutdown => ended = true,
                _ => {}
            }
        }
        assert_eq!(agreed, 4);
        assert!(ended, "subscribers are told that the swarm ended");
    }

    #[tokio::test]
    async fn rejected_work_goes_back_to_its_author_a_limited_number_of_times() {
        let model = mock_model(Arc::new(|body| {
            Ok(if is_review(body) {
                "REJECTED: needs error handling".to_string()
            } else {
                "Here is my work.".to_string()
            })
        }));
        let config = SwarmConfig {
            roles: vec!["implementer".to_string(), "reviewer".to_string()],
            ..SwarmConfig::default()
        };
        let engine = swarm(config, &model).await;
        engine.start().await.unwrap();
        until_it_ends(&engine).await;

        // Each of the two agents: the first try and two revisions.
        let entries = engine.consensus_snapshot().await;
        assert_eq!(entries.len(), 2 * (1 + MAX_REVISIONS));
        assert_eq!(
            statuses(&entries, consensus::EntryStatus::Rejected),
            entries.len()
        );
        assert!(
            entries
                .iter()
                .all(|e| e.feedback == ["needs error handling"])
        );
        assert!(
            entries
                .iter()
                .any(|e| e.task.contains("needs error handling")),
            "the feedback reached the author"
        );
        assert_eq!(model.tasks.load(Ordering::SeqCst), 6);
        assert_eq!(model.reviews.load(Ordering::SeqCst), 6);
        for agent in engine.agent_snapshot().await {
            assert!(
                matches!(agent.status, AgentStatus::Idle),
                "{}",
                agent.status
            );
        }
    }

    #[tokio::test]
    async fn stop_ends_the_agents_and_the_swarm_can_start_again() {
        let model = mock_model(Arc::new(|_| {
            // A model that takes its time.
            std::thread::sleep(std::time::Duration::from_secs(20));
            Ok("late".to_string())
        }));
        let engine = swarm(SwarmConfig::default(), &model).await;

        engine.start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(engine.is_running().await);
        assert_eq!(engine.status().await.working_agents, 4);

        let asked = std::time::Instant::now();
        engine.stop().await.unwrap();
        assert!(asked.elapsed() < std::time::Duration::from_secs(3));
        assert!(!engine.is_running().await);
        assert_eq!(engine.status().await.idle_agents, 4);
        assert!(
            engine.jobs.lock().unwrap().is_empty(),
            "no agent task outlives the stop"
        );
        // Stopping twice is fine.
        engine.stop().await.unwrap();

        // The stop left nothing behind that ends the next run at once.
        engine.start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(engine.is_running().await);
        assert_eq!(engine.status().await.working_agents, 4);
        // Starting a running swarm changes nothing.
        engine.start().await.unwrap();
        assert_eq!(engine.jobs.lock().unwrap().len(), 4);

        // A shutdown event from a host ends it too.
        engine.send_event(SwarmEvent::Shutdown).unwrap();
        until_it_ends(&engine).await;
        assert_eq!(engine.status().await.working_agents, 0);
    }

    #[tokio::test]
    async fn the_cycle_limit_ends_the_run_and_a_new_run_counts_from_zero() {
        let model = mock_model(agreeable());
        let config = SwarmConfig {
            cycle_limit: 2,
            ..SwarmConfig::default()
        };
        let engine = swarm(config, &model).await;
        engine.start().await.unwrap();
        until_it_ends(&engine).await;
        assert_eq!(engine.status().await.cycles_completed, 2);
        assert_eq!(engine.status().await.working_agents, 0);

        engine.start().await.unwrap();
        until_it_ends(&engine).await;
        assert_eq!(engine.status().await.cycles_completed, 2);
    }

    #[tokio::test]
    async fn without_the_consensus_requirement_nothing_is_reviewed() {
        let model = mock_model(agreeable());
        let config = SwarmConfig {
            consensus_required: false,
            ..SwarmConfig::default()
        };
        let engine = swarm(config, &model).await;
        engine.start().await.unwrap();
        until_it_ends(&engine).await;
        let entries = engine.consensus_snapshot().await;
        assert_eq!(statuses(&entries, consensus::EntryStatus::Approved), 4);
        assert_eq!(model.reviews.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_failed_review_leaves_the_work_undecided_and_nobody_waiting() {
        let model = mock_model(Arc::new(|body| {
            if is_review(body) {
                Err("400 Bad Request")
            } else {
                Ok("Here is my work.".to_string())
            }
        }));
        let config = SwarmConfig {
            roles: vec!["implementer".to_string(), "reviewer".to_string()],
            ..SwarmConfig::default()
        };
        let engine = swarm(config, &model).await;
        engine.start().await.unwrap();
        until_it_ends(&engine).await;

        let entries = engine.consensus_snapshot().await;
        assert_eq!(statuses(&entries, consensus::EntryStatus::Pending), 2);
        for agent in engine.agent_snapshot().await {
            assert!(
                !matches!(
                    agent.status,
                    AgentStatus::WaitingForConsensus { .. } | AgentStatus::Reviewing { .. }
                ),
                "{}: {}",
                agent.id,
                agent.status
            );
            assert_eq!(agent.errors_count, 1, "its failed review");
        }
    }

    #[tokio::test]
    async fn a_swarm_without_agents_does_not_start_and_a_new_prompt_starts_over() {
        let empty = SwarmEngine::new(SwarmConfig::default());
        let error = empty.start().await.unwrap_err().to_string();
        assert!(error.contains("no agents"), "{error}");
        assert!(!empty.is_running().await);

        let model = mock_model(agreeable());
        let engine = swarm(SwarmConfig::default(), &model).await;
        engine.start().await.unwrap();
        until_it_ends(&engine).await;
        assert_eq!(engine.status().await.consensus_entries, 4);

        engine
            .init_with_provider(
                "Something else",
                &crate::config::Config::default(),
                model.provider.clone(),
            )
            .await
            .unwrap();
        let status = engine.status().await;
        assert_eq!((status.consensus_entries, status.cycles_completed), (0, 0));
    }

    #[tokio::test]
    async fn dropping_an_engine_ends_its_agents() {
        let model = mock_model(Arc::new(|_| {
            std::thread::sleep(std::time::Duration::from_secs(20));
            Ok("late".to_string())
        }));
        let engine = swarm(SwarmConfig::default(), &model).await;
        engine.start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let jobs: Vec<tokio::task::AbortHandle> = engine.jobs.lock().unwrap().clone();
        assert_eq!(jobs.len(), 4);
        drop(engine);
        for _ in 0..100 {
            if jobs.iter().all(|job| job.is_finished()) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("agent tasks kept running after their engine was dropped");
    }

    #[tokio::test]
    async fn test_swarm_status_display() {
        let status = SwarmStatus {
            running: true,
            total_agents: 4,
            working_agents: 2,
            idle_agents: 1,
            error_agents: 1,
            cycles_completed: 5,
            cycle_limit: 50,
            consensus_entries: 3,
        };

        let output = format!("{}", status);
        assert!(output.contains("Swarm Status"));
        assert!(output.contains("4 total"));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Lightweight multi-provider swarm query (v1.5 quick query)
// ─────────────────────────────────────────────────────────────────────────────

/// Result from a single provider in a swarm query.
#[derive(Debug, Clone)]
pub struct SwarmQueryResult {
    pub provider: String,
    pub model: String,
    pub response: String,
    pub latency_ms: u64,
    pub tokens_used: Option<u32>,
}

/// Send a query to multiple providers in parallel and collect responses.
pub async fn swarm_query(
    query: &str,
    providers: &[(String, crate::providers::Provider, String)], // (name, provider, model)
    system_prompt: Option<&str>,
) -> Vec<SwarmQueryResult> {
    let mut handles = Vec::new();

    for (name, provider, model) in providers.iter().cloned() {
        let query = query.to_string();
        let system = system_prompt.map(|s| s.to_string());
        let handle = tokio::spawn(async move {
            let start = std::time::Instant::now();

            let messages = if let Some(ref sys) = system {
                vec![
                    crate::providers::Message {
                        role: "system".to_string(),
                        content: sys.clone(),
                        images: None,
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                    },
                    crate::providers::Message {
                        role: "user".to_string(),
                        content: query,
                        images: None,
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                    },
                ]
            } else {
                vec![crate::providers::Message {
                    role: "user".to_string(),
                    content: query,
                    images: None,
                    reasoning_content: None,
                    tool_calls: None,
                    tool_call_id: None,
                }]
            };

            let request = crate::providers::ChatRequest::new(model.clone(), messages, false);

            match provider.chat(request).await {
                Ok(response) => {
                    let latency = start.elapsed().as_millis() as u64;
                    let content = response
                        .choices
                        .into_iter()
                        .next()
                        .map(|c| c.message.content)
                        .unwrap_or_default();
                    SwarmQueryResult {
                        provider: name,
                        model,
                        response: content,
                        latency_ms: latency,
                        tokens_used: response.usage.map(|u| u.total_tokens),
                    }
                }
                Err(e) => {
                    let latency = start.elapsed().as_millis() as u64;
                    SwarmQueryResult {
                        provider: name,
                        model,
                        response: format!("❌ Error: {}", e),
                        latency_ms: latency,
                        tokens_used: None,
                    }
                }
            }
        });
        handles.push(handle);
    }

    let mut results = Vec::new();
    for handle in handles {
        if let Ok(result) = handle.await {
            results.push(result);
        }
    }

    results.sort_by(|a, b| a.provider.cmp(&b.provider));
    results
}

/// Format swarm query results into a consensus/divergence view.
pub fn format_swarm_consensus(results: &[SwarmQueryResult]) -> String {
    if results.is_empty() {
        return "🐝 No responses from swarm.".to_string();
    }

    let mut lines = vec![
        format!("🐝 Swarm Consensus ({} providers):", results.len()),
        "─".repeat(60),
    ];

    // Per-provider responses
    for r in results {
        let status = if r.response.starts_with("❌") {
            "🔴"
        } else {
            "🟢"
        };
        lines.push(format!(
            "{} {} ({}) — {}ms | tokens: {}",
            status,
            r.provider,
            r.model,
            r.latency_ms,
            r.tokens_used
                .map(|t| t.to_string())
                .unwrap_or_else(|| "?".to_string())
        ));
        if !r.response.starts_with("❌") {
            // Truncate long responses for the summary view
            let preview: String = r.response.lines().take(8).collect::<Vec<_>>().join("\n");
            let truncated = if r.response.lines().count() > 8 {
                format!(
                    "{}\n... ({} more lines)",
                    preview,
                    r.response.lines().count() - 8
                )
            } else {
                preview
            };
            for line in truncated.lines() {
                lines.push(format!("    {}", line));
            }
        } else {
            lines.push(format!("    {}", r.response));
        }
        lines.push(String::new());
    }

    // Simple consensus detection: group identical responses
    let mut groups: std::collections::HashMap<String, Vec<&str>> = std::collections::HashMap::new();
    for r in results.iter().filter(|r| !r.response.starts_with("❌")) {
        groups
            .entry(r.response.clone())
            .or_default()
            .push(&r.provider);
    }

    if groups.len() == 1 && !groups.is_empty() {
        lines.push("✅ CONSENSUS: All providers agree.".to_string());
    } else if groups.len() > 1 {
        lines.push("⚠️  DIVERGENCE detected:".to_string());
        for (idx, (response, providers)) in groups.iter().enumerate() {
            lines.push(format!(
                "  Group {} ({}): {}",
                idx + 1,
                providers.len(),
                providers.join(", ")
            ));
            let preview: String = response.lines().take(3).collect::<Vec<_>>().join("\n");
            for line in preview.lines() {
                lines.push(format!("    {}", line));
            }
            if response.lines().count() > 3 {
                lines.push(format!(
                    "    ... ({} more lines)",
                    response.lines().count() - 3
                ));
            }
        }
    }

    lines.join("\n")
}
