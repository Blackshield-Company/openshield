use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::providers::{ChatRequest, Message, Provider};
use crate::tools::{AsyncToolExecutor, detect_tool_suggestions};

use super::{AgentId, AgentStatus, SwarmAgent, SwarmEvent};

/// Context maintained per agent for conversation history.
pub struct AgentContext {
    pub messages: Vec<Message>,
    pub task_history: Vec<String>,
    pub tool_calls_count: usize,
}

impl AgentContext {
    pub fn new(system_prompt: &str) -> Self {
        Self {
            messages: vec![Message {
                role: "system".to_string(),
                content: system_prompt.to_string(),
                images: None,
                tool_call_id: None,
                tool_calls: None,
                reasoning_content: None,
            }],
            task_history: Vec::new(),
            tool_calls_count: 0,
        }
    }

    pub fn add_user_message(&mut self, content: &str) {
        self.messages.push(Message {
            role: "user".to_string(),
            content: content.to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });
    }

    pub fn add_assistant_message(&mut self, content: &str) {
        self.messages.push(Message {
            role: "assistant".to_string(),
            content: content.to_string(),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });
    }

    pub fn add_tool_result(&mut self, tool_name: &str, result: &str) {
        self.messages.push(Message {
            role: "user".to_string(),
            content: format!("TOOL_RESULT:{}\n{}", tool_name, result),
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });
    }

    /// Trim context to stay within model limits (simple sliding window).
    pub fn trim_context(&mut self, max_messages: usize) {
        if self.messages.len() <= max_messages {
            return;
        }
        // Always keep system message
        let system = self.messages.remove(0);
        let keep_count = max_messages - 1;
        let start = self.messages.len().saturating_sub(keep_count);
        let mut trimmed: Vec<Message> = self.messages.drain(start..).collect();
        trimmed.insert(0, system);
        self.messages = trimmed;
    }
}

/// Runner that executes a single agent's task loop with real LLM calls.
pub struct AgentRunner {
    agent_id: AgentId,
    provider: Provider,
    model: String,
    event_tx: mpsc::UnboundedSender<SwarmEvent>,
    context: Arc<RwLock<AgentContext>>,
    max_iterations: usize,
    security_engine: crate::security::SecurityEngine,
}

impl AgentRunner {
    pub fn new(
        agent_id: AgentId,
        provider: Provider,
        model: String,
        event_tx: mpsc::UnboundedSender<SwarmEvent>,
        system_prompt: &str,
    ) -> Self {
        let security_engine = crate::security::SecurityEngine::new(
            crate::security::SecurityConfig::load_or_default_logged(),
        )
        .unwrap_or_else(|e| {
            tracing::warn!(
                "Failed to initialize security engine for swarm agent: {}. \
                 Its tool calls are refused.",
                e
            );
            // Not the defaults: they allow more than the user's rules may.
            let mut rules = crate::security::SecurityConfig::ask_for_everything();
            rules.choose_sandbox("off");
            crate::security::SecurityEngine::new(rules).unwrap_or_else(|_| {
                panic!("Failed to create default security engine for swarm agent");
            })
        });

        Self {
            agent_id,
            provider,
            model,
            event_tx,
            context: Arc::new(RwLock::new(AgentContext::new(system_prompt))),
            max_iterations: 10,
            security_engine,
        }
    }

    /// Execute a task: call LLM, optionally run tools, return result.
    pub async fn execute_task(
        &self,
        task: &str,
        agents: &Arc<RwLock<HashMap<AgentId, SwarmAgent>>>,
        agent_id: &AgentId,
    ) -> Result<String> {
        info!(
            "🐝 Agent {} executing: {}",
            self.agent_id,
            task.chars().take(60).collect::<String>()
        );

        // Update status to Working
        {
            let mut agents_lock = agents.write().await;
            if let Some(agent) = agents_lock.get_mut(agent_id) {
                agent.status = AgentStatus::Working {
                    task: task.to_string(),
                    started_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                };
            }
        }

        // Broadcast activity start
        let _ = self.event_tx.send(SwarmEvent::AgentActivity {
            agent_id: self.agent_id.clone(),
            activity: format!("Starting: {}", task.chars().take(80).collect::<String>()),
        });

        let mut ctx = self.context.write().await;
        ctx.add_user_message(task);
        ctx.trim_context(20); // Keep last 20 messages + system
        let mut messages = ctx.messages.clone();
        drop(ctx);

        let mut final_result = String::new();

        for iteration in 0..self.max_iterations {
            debug!(
                "🐝 Agent {} iteration {}/{}",
                self.agent_id,
                iteration + 1,
                self.max_iterations
            );

            let request = ChatRequest::new(self.model.clone(), messages.clone(), true);

            // Get agent name/role for chunk events
            let (agent_name, agent_role) = {
                let agents_lock = agents.read().await;
                if let Some(agent) = agents_lock.get(agent_id) {
                    (agent.name.clone(), agent.role.name.clone())
                } else {
                    (self.agent_id.clone(), "Unknown".to_string())
                }
            };

            let response = match tokio::time::timeout(
                std::time::Duration::from_secs(180), // 3 min — swarm agents run in parallel, requests queue
                self.provider.chat_stream(request),
            )
            .await
            {
                Ok(Ok((chunks, _metrics))) => {
                    let mut full_content = String::new();
                    for (i, chunk) in chunks.iter().enumerate() {
                        full_content.push_str(chunk);
                        // Filter persona-preamble from streaming chunks
                        let filtered_chunk =
                            crate::swarm::persona_filter::strip_persona_preamble(chunk);
                        if !filtered_chunk.is_empty() {
                            let _ = self.event_tx.send(SwarmEvent::AgentChunk {
                                agent_id: self.agent_id.clone(),
                                agent_name: agent_name.clone(),
                                role: agent_role.clone(),
                                chunk: filtered_chunk,
                                is_final: i == chunks.len() - 1,
                            });
                        }
                    }
                    crate::swarm::persona_filter::strip_persona_preamble(&full_content)
                }
                Ok(Err(e)) => {
                    let err_msg = format!("LLM call failed: {}", e);
                    error!("🐝 Agent {}: {}", self.agent_id, err_msg);
                    let _ = self.event_tx.send(SwarmEvent::AgentError {
                        agent_id: self.agent_id.clone(),
                        error: err_msg.clone(),
                    });
                    {
                        let mut agents_lock = agents.write().await;
                        if let Some(agent) = agents_lock.get_mut(agent_id) {
                            agent.status = AgentStatus::Error {
                                message: err_msg.clone(),
                            };
                        }
                    }
                    return Err(anyhow::anyhow!(err_msg));
                }
                Err(_) => {
                    let err_msg = "LLM call timed out after 180s".to_string();
                    error!("🐝 Agent {}: {}", self.agent_id, err_msg);
                    let _ = self.event_tx.send(SwarmEvent::AgentError {
                        agent_id: self.agent_id.clone(),
                        error: err_msg.clone(),
                    });
                    {
                        let mut agents_lock = agents.write().await;
                        if let Some(agent) = agents_lock.get_mut(agent_id) {
                            agent.status = AgentStatus::Error {
                                message: err_msg.clone(),
                            };
                        }
                    }
                    return Err(anyhow::anyhow!(err_msg));
                }
            };

            let content = response;

            if content.is_empty() {
                warn!("🐝 Agent {} returned empty response", self.agent_id);
                break;
            }

            // Check for tool suggestions in the response
            let suggestions = detect_tool_suggestions(&content);
            if suggestions.is_empty() {
                // No tools needed — we're done
                final_result = content.clone();
                {
                    let mut ctx = self.context.write().await;
                    ctx.add_assistant_message(&content);
                }
                break;
            }

            // Execute the first suggested tool
            let suggestion = &suggestions[0];
            info!(
                "🐝 Agent {} using tool: {}",
                self.agent_id, suggestion.tool_name
            );

            // Broadcast tool call
            let _ = self.event_tx.send(SwarmEvent::AgentToolCall {
                agent_id: self.agent_id.clone(),
                tool_name: suggestion.tool_name.clone(),
                args: suggestion.args.chars().take(100).collect::<String>(),
            });

            // Security gate — apply security checks before executing any tool
            match self
                .security_engine
                .check_tool_call(&suggestion.tool_name, &suggestion.args)
            {
                crate::security::SecurityDecision::Allow => {}
                crate::security::SecurityDecision::RequireApproval { reason, .. } => {
                    let msg = format!(
                        "🔒 Tool '{}' requires approval (swarm agent): {}",
                        suggestion.tool_name, reason
                    );
                    let _ = self.event_tx.send(SwarmEvent::AgentToolResult {
                        agent_id: self.agent_id.clone(),
                        tool_name: suggestion.tool_name.clone(),
                        result: msg.clone(),
                        success: false,
                    });
                    {
                        let mut ctx = self.context.write().await;
                        ctx.add_assistant_message(&content);
                        ctx.add_tool_result(&suggestion.tool_name, &msg);
                    }
                    messages = self.context.read().await.messages.clone();
                    continue;
                }
                crate::security::SecurityDecision::Deny { reason } => {
                    let msg = format!(
                        "🚫 Tool '{}' blocked (swarm agent): {}",
                        suggestion.tool_name, reason
                    );
                    let _ = self.event_tx.send(SwarmEvent::AgentToolResult {
                        agent_id: self.agent_id.clone(),
                        tool_name: suggestion.tool_name.clone(),
                        result: msg.clone(),
                        success: false,
                    });
                    {
                        let mut ctx = self.context.write().await;
                        ctx.add_assistant_message(&content);
                        ctx.add_tool_result(&suggestion.tool_name, &msg);
                    }
                    messages = self.context.read().await.messages.clone();
                    continue;
                }
            }

            let executor = AsyncToolExecutor::new();
            let (tool_result, _success) = match executor
                .execute_with_timeout(
                    suggestion.tool_name.clone(),
                    suggestion.args.clone(),
                    30000, // 30s timeout per tool call
                )
                .await
            {
                Ok((result, metrics)) => {
                    let success = metrics.success;
                    let formatted = if success {
                        format!(
                            "✅ {} ({}ms)\n{}",
                            suggestion.tool_name, metrics.duration_ms, result
                        )
                    } else {
                        format!(
                            "❌ {} ({}ms)\n{}",
                            suggestion.tool_name, metrics.duration_ms, result
                        )
                    };
                    let _ = self.event_tx.send(SwarmEvent::AgentToolResult {
                        agent_id: self.agent_id.clone(),
                        tool_name: suggestion.tool_name.clone(),
                        result: result.clone(),
                        success,
                    });
                    (formatted, success)
                }
                Err(e) => {
                    let err = format!("Tool execution error: {}", e);
                    let _ = self.event_tx.send(SwarmEvent::AgentToolResult {
                        agent_id: self.agent_id.clone(),
                        tool_name: suggestion.tool_name.clone(),
                        result: err.clone(),
                        success: false,
                    });
                    (err, false)
                }
            };

            {
                let mut ctx = self.context.write().await;
                ctx.add_assistant_message(&content);
                ctx.add_tool_result(&suggestion.tool_name, &tool_result);
                ctx.tool_calls_count += 1;
            }

            // Update messages for next iteration
            let ctx = self.context.read().await;
            messages = ctx.messages.clone();
            drop(ctx);

            final_result.push_str(&format!(
                "\n\n[Tool: {}]\n{}",
                suggestion.tool_name, tool_result
            ));
        }

        // Update agent status to completed
        {
            let mut agents_lock = agents.write().await;
            if let Some(agent) = agents_lock.get_mut(agent_id) {
                agent.status = AgentStatus::Completed {
                    result: final_result.clone(),
                };
                agent.cycles_completed += 1;
                agent.last_activity = Some(format!("Completed: {}", task));
            }
        }

        // Send work completed event
        let _ = self.event_tx.send(SwarmEvent::WorkCompleted {
            agent_id: self.agent_id.clone(),
            task: task.to_string(),
            result: final_result.clone(),
        });

        info!(
            "🐝 Agent {} completed task ({} chars result)",
            self.agent_id,
            final_result.len()
        );
        Ok(final_result)
    }

    /// Review another agent's work: `(approved, feedback)`.
    ///
    /// The review is asked on its own, with this agent's role but outside
    /// its running conversation, so a review neither disturbs the agent's
    /// own task nor fills its context with other agents' work.
    pub async fn review_work(
        &self,
        target_agent: &AgentId,
        task: &str,
        work_content: &str,
    ) -> Result<(bool, String)> {
        info!("🐝 Agent {} reviewing {}", self.agent_id, target_agent);

        let review_prompt = format!(
            "Review the following work from agent {target_agent}.\n\nTheir task: {task}\n\n\
             Their work:\n{}\n\n\
             Start your answer with exactly one of:\n\
             APPROVED: <brief reason>\n\
             REJECTED: <specific feedback for improvement>",
            crate::utils::truncate_str(work_content, MAX_REVIEWED_BYTES)
        );

        let mut messages: Vec<Message> = self
            .context
            .read()
            .await
            .messages
            .iter()
            .filter(|message| message.role == "system")
            .take(1)
            .cloned()
            .collect();
        messages.push(Message {
            role: "user".to_string(),
            content: review_prompt,
            images: None,
            tool_call_id: None,
            tool_calls: None,
            reasoning_content: None,
        });

        let request = ChatRequest::new(self.model.clone(), messages, false);
        let response = tokio::time::timeout(REVIEW_TIMEOUT, self.provider.chat(request))
            .await
            .map_err(|_| {
                anyhow::anyhow!("review timed out after {} s", REVIEW_TIMEOUT.as_secs())
            })??;

        let content = response
            .choices
            .into_iter()
            .next()
            .map(|c| c.message.content)
            .unwrap_or_default();
        let content = crate::swarm::persona_filter::strip_persona_preamble(&content);
        if content.trim().is_empty() {
            anyhow::bail!("the reviewer gave no answer");
        }

        let (approved, feedback) = parse_verdict(&content);
        info!(
            "🐝 Agent {} review of {}: {}",
            self.agent_id,
            target_agent,
            if approved { "APPROVED" } else { "REJECTED" }
        );
        Ok((approved, feedback))
    }
}

/// How long one review may take.
const REVIEW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Most of an agent's work that is shown to a reviewer.
const MAX_REVIEWED_BYTES: usize = 24_000;

/// Read a reviewer's answer: `(approved, what it said after the verdict)`.
///
/// Models decorate the verdict ("**APPROVED**: …", "Verdict: REJECTED"), so
/// the first line that starts with one of the two words decides, after
/// markup and a "Verdict:" label. The words elsewhere say nothing: "cannot
/// be approved" is not an approval. An answer without a verdict line is a
/// rejection: work is not accepted on an answer that never says so.
pub(crate) fn parse_verdict(answer: &str) -> (bool, String) {
    let trim = |text: &str| -> String {
        text.trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, ':' | '*' | '-' | '_' | '.' | '#' | '>' | '`')
        })
        .to_string()
    };
    let starts = |text: &str, word: &str| {
        text.get(..word.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(word))
            && !text[word.len()..].starts_with(char::is_alphabetic)
    };
    let mut rest = answer;
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        let mut line = trim(line);
        for label in ["final verdict", "verdict", "decision"] {
            if starts(&line, label) {
                line = trim(&line[label.len()..]);
                break;
            }
        }
        for (word, approved) in [("APPROVED", true), ("REJECTED", false)] {
            if starts(&line, word) {
                let said = trim(&format!("{}\n{after}", trim(&line[word.len()..])));
                let said = if said.is_empty() {
                    answer.trim().to_string()
                } else {
                    said
                };
                return (approved, said);
            }
        }
        rest = after;
    }
    (false, answer.trim().to_string())
}

/// Build a provider for a swarm agent from global config.
pub fn build_agent_provider(config: &Config) -> Result<Provider> {
    let (provider_name, provider_config) = config
        .find_provider_for_model(&config.default_model)
        .unwrap_or_else(|| {
            config
                .providers
                .iter()
                .next()
                .map(|(name, cfg)| (name.clone(), cfg.clone()))
                .unwrap_or_else(|| {
                    (
                        "local".to_string(),
                        crate::config::ProviderConfig {
                            base_url: "http://127.0.0.1:8080/v1".to_string(),
                            api_key: "local".to_string(),
                            models: vec![],
                            kind: crate::config::ProviderKind::OpenAiCompatible,
                            headers: std::collections::HashMap::new(),
                            env_file: None,
                        },
                    )
                })
        });

    Ok(Provider::new(
        provider_name,
        provider_config.base_url,
        provider_config.api_key,
        provider_config.kind,
        provider_config.headers,
    ))
}

#[cfg(test)]
mod verdict_tests {
    use super::parse_verdict;

    #[test]
    fn verdicts_are_read_however_they_are_dressed() {
        for (answer, approved, feedback) in [
            ("APPROVED: solid design", true, "solid design"),
            ("approved - fine", true, "fine"),
            ("**APPROVED**: covers the cases", true, "covers the cases"),
            (
                "Verdict: REJECTED: no error handling",
                false,
                "no error handling",
            ),
            ("REJECTED", false, "REJECTED"),
            (
                "This is NOT APPROVED: missing tests",
                false,
                "This is NOT APPROVED: missing tests",
            ),
            (
                "DISAPPROVED: wrong approach",
                false,
                "DISAPPROVED: wrong approach",
            ),
            ("It isn't approved yet.", false, "It isn't approved yet."),
            (
                "This work cannot be approved: it deletes data",
                false,
                "This work cannot be approved: it deletes data",
            ),
            (
                "Not yet approved: missing tests",
                false,
                "Not yet approved: missing tests",
            ),
            (
                "Looks fine to me overall.",
                false,
                "Looks fine to me overall.",
            ),
            (
                "REJECTED: it could be APPROVED after fixes",
                false,
                "it could be APPROVED after fixes",
            ),
            (
                "APPROVED: nothing was REJECTED",
                true,
                "nothing was REJECTED",
            ),
        ] {
            assert_eq!(
                parse_verdict(answer),
                (approved, feedback.to_string()),
                "{answer}"
            );
        }
    }
}
