use anyhow::{Context, Result};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::bpf_intf::sched_decision;

/// A single task the LLM needs to place.
#[derive(Debug, Serialize)]
pub struct TaskInfo {
    pub pid: i32,
    pub name: String,
    pub prev_cpu: i32,
    pub weight: u64,
}

/// A single CPU the LLM can target.
#[derive(Debug, Serialize)]
pub struct CpuInfo {
    pub id: u32,
}

/// One entry in the LLM's JSON response array.
#[derive(Debug, Deserialize)]
struct LlmDecision {
    pid: i32,
    cpu: i32,
    #[serde(default = "default_slice_ms")]
    slice_ms: u64,
}

fn default_slice_ms() -> u64 {
    5
}

/// OpenAI-compatible chat message.
#[derive(Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

/// Request body for /v1/chat/completions.
#[derive(Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    temperature: f64,
    stream: bool,
}

/// Minimal response parsing.
#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessageResp,
}

#[derive(Deserialize)]
struct ChatMessageResp {
    content: String,
}

pub struct LlmClient {
    client: reqwest::blocking::Client,
    url: String,
    model: String,
    num_cpus: u32,
}

impl LlmClient {
    pub fn new(url: &str, model: &str, timeout: Duration, num_cpus: u32) -> Result<Self> {
        let client = reqwest::blocking::ClientBuilder::new()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(timeout)
            .build()
            .context("failed to create HTTP client")?;

        Ok(Self {
            client,
            url: url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            num_cpus,
        })
    }

    /// Ask the LLM to place a batch of tasks. Returns (pid, sched_decision) pairs.
    pub fn schedule_tasks(
        &self,
        tasks: &[TaskInfo],
        cpus: &[CpuInfo],
    ) -> Result<Vec<(u32, sched_decision)>> {
        let system_prompt = "You are a Linux CPU scheduler. \
            Respond ONLY with a JSON array, no markdown fences, no explanation. \
            Each element: {\"pid\":N,\"cpu\":N,\"slice_ms\":N}. \
            Rules: balance load across CPUs, prefer prev_cpu for cache affinity, \
            slice_ms between 1 and 20.";

        let user_prompt = format!(
            "CPUS: {}\nTASKS: {}",
            serde_json::to_string(cpus)?,
            serde_json::to_string(tasks)?
        );

        debug!("LLM prompt: {}", user_prompt);

        let req = ChatRequest {
            model: self.model.clone(),
            messages: vec![
                ChatMessage {
                    role: "system".into(),
                    content: system_prompt.into(),
                },
                ChatMessage {
                    role: "user".into(),
                    content: user_prompt,
                },
            ],
            temperature: 0.0,
            stream: false,
        };

        let endpoint = format!("{}/v1/chat/completions", self.url);
        let resp = self
            .client
            .post(&endpoint)
            .json(&req)
            .send()
            .context("LLM HTTP request failed")?;

        if !resp.status().is_success() {
            anyhow::bail!("LLM returned HTTP {}", resp.status());
        }

        let body: ChatResponse = resp.json().context("failed to parse LLM response")?;

        let content = body
            .choices
            .first()
            .map(|c| c.message.content.as_str())
            .unwrap_or("[]");

        debug!("LLM response: {}", content);

        self.parse_response(content, tasks)
    }

    fn parse_response(
        &self,
        raw: &str,
        tasks: &[TaskInfo],
    ) -> Result<Vec<(u32, sched_decision)>> {
        // Strip markdown fences if present
        let cleaned = raw
            .trim()
            .strip_prefix("```json")
            .or_else(|| raw.trim().strip_prefix("```"))
            .unwrap_or(raw.trim());
        let cleaned = cleaned
            .strip_suffix("```")
            .unwrap_or(cleaned)
            .trim();

        // Try to find the JSON array within the response
        let json_str = if let Some(start) = cleaned.find('[') {
            if let Some(end) = cleaned.rfind(']') {
                &cleaned[start..=end]
            } else {
                cleaned
            }
        } else {
            cleaned
        };

        let llm_decisions: Vec<LlmDecision> = match serde_json::from_str(json_str) {
            Ok(d) => d,
            Err(e) => {
                warn!("failed to parse LLM JSON: {} (raw: {})", e, raw);
                return Ok(self.fallback_decisions(tasks));
            }
        };

        let mut results = Vec::new();
        let mut seen_pids: std::collections::HashSet<i32> = std::collections::HashSet::new();

        for dec in &llm_decisions {
            seen_pids.insert(dec.pid);
            let cpu = dec.cpu.clamp(0, self.num_cpus as i32 - 1);
            let slice_ms = dec.slice_ms.clamp(1, 20);
            results.push((
                dec.pid as u32,
                sched_decision {
                    target_cpu: cpu,
                    slice_ns: slice_ms * 1_000_000,
                },
            ));
        }

        // Fill in any tasks the LLM didn't mention with fallback
        for task in tasks {
            if !seen_pids.contains(&task.pid) {
                results.push((
                    task.pid as u32,
                    sched_decision {
                        target_cpu: task.prev_cpu,
                        slice_ns: 5_000_000,
                    },
                ));
            }
        }

        Ok(results)
    }

    /// Generate fallback decisions using prev_cpu.
    pub fn fallback_decisions(&self, tasks: &[TaskInfo]) -> Vec<(u32, sched_decision)> {
        tasks
            .iter()
            .map(|t| {
                (
                    t.pid as u32,
                    sched_decision {
                        target_cpu: t.prev_cpu,
                        slice_ns: 5_000_000,
                    },
                )
            })
            .collect()
    }
}
