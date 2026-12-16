use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
struct ThreadMeta {
    id: Option<String>,
    title: Option<String>,
    worktree: Option<String>,
}

#[derive(Debug, Clone)]
struct StepUsage {
    step: usize,
    prompt_tokens: u64,
    completion_tokens: u64,
    cache_hit_tokens: u64,
    duration_ms: u64,
    reasoning_chars: usize,
    tool_name: String,
}

#[derive(Debug, Clone)]
struct ToolCallSpan {
    index: usize,
    name: String,
    duration_secs: f64,
    is_error: bool,
    output_bytes: usize,
    args_preview: String,
}

#[derive(Debug, Default)]
struct ToolStats {
    count: usize,
    errors: usize,
    total_secs: f64,
    max_secs: f64,
}

#[derive(Debug, Clone)]
struct BucketStats {
    label: &'static str,
    steps: usize,
    comp_tokens: u64,
    duration_ms: u64,
    hit_pct_sum: f64,
}

#[derive(Debug)]
pub struct TraceReport {
    meta: ThreadMeta,
    total_events: usize,
    total_span_secs: f64,
    llm_steps: usize,
    parallel_steps: usize,
    tool_invoked: usize,
    tool_completed: usize,
    llm_duration_secs: f64,
    tool_wall_secs: f64,
    harness_overhead_secs: f64,
    total_prompt_tokens: u64,
    total_cache_hit_tokens: u64,
    total_completion_tokens: u64,
    peak_prompt_tokens: u64,
    low_cache_steps: usize,
    prompt_drop_steps: usize,
    reasoning_chars: usize,
    args_chars: usize,
    output_chars: usize,
    buckets: Vec<BucketStats>,
    tool_stats: BTreeMap<String, ToolStats>,
    slowest_tools: Vec<ToolCallSpan>,
    slowest_llm: Vec<StepUsage>,
}

pub fn run_trace_command(path: &Path, top: usize, as_json: bool) -> Result<()> {
    let (meta, jsonl) = load_trace_inputs(path)?;
    let report = analyze_trace(meta, &jsonl, top)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report.to_json())?);
    } else {
        print!("{}", report.render_text());
    }
    Ok(())
}

fn load_trace_inputs(path: &Path) -> Result<(ThreadMeta, String)> {
    if !path.exists() {
        bail!("trace path does not exist: {}", path.display());
    }
    if path.is_dir() {
        let events_path = path.join("events.jsonl");
        let jsonl = std::fs::read_to_string(&events_path)
            .with_context(|| format!("failed to read {}", events_path.display()))?;
        let meta = std::fs::read_to_string(path.join("thread.json"))
            .ok()
            .and_then(|s| parse_thread_meta(&s))
            .unwrap_or(ThreadMeta {
                id: None,
                title: None,
                worktree: None,
            });
        return Ok((meta, jsonl));
    }

    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        let list_out = Command::new("tar")
            .arg("-tzf")
            .arg(path)
            .output()
            .context("failed to invoke `tar` to inspect archive")?;
        if !list_out.status.success() {
            bail!(
                "tar list failed: {}",
                String::from_utf8_lossy(&list_out.stderr).trim()
            );
        }
        let entries: Vec<String> = String::from_utf8_lossy(&list_out.stdout)
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        let events_entry = entries
            .iter()
            .find(|e| e.ends_with("events.jsonl"))
            .cloned()
            .context("archive does not contain an `events.jsonl` entry")?;
        let events_out = Command::new("tar")
            .arg("-xOzf")
            .arg(path)
            .arg(&events_entry)
            .output()
            .context("failed to extract events.jsonl from archive")?;
        if !events_out.status.success() {
            bail!(
                "tar extract failed: {}",
                String::from_utf8_lossy(&events_out.stderr).trim()
            );
        }
        let jsonl = String::from_utf8_lossy(&events_out.stdout).into_owned();

        let meta = entries
            .iter()
            .find(|e| e.ends_with("thread.json"))
            .and_then(|entry| {
                let out = Command::new("tar")
                    .arg("-xOzf")
                    .arg(path)
                    .arg(entry)
                    .output()
                    .ok()?;
                if !out.status.success() {
                    return None;
                }
                parse_thread_meta(&String::from_utf8_lossy(&out.stdout))
            })
            .unwrap_or(ThreadMeta {
                id: None,
                title: None,
                worktree: None,
            });
        return Ok((meta, jsonl));
    }

    let jsonl = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let meta = path
        .parent()
        .and_then(|p| std::fs::read_to_string(p.join("thread.json")).ok())
        .and_then(|s| parse_thread_meta(&s))
        .unwrap_or(ThreadMeta {
            id: None,
            title: None,
            worktree: None,
        });
    Ok((meta, jsonl))
}

fn parse_thread_meta(raw: &str) -> Option<ThreadMeta> {
    let v: Value = serde_json::from_str(raw).ok()?;
    Some(ThreadMeta {
        id: v["id"].as_str().map(ToOwned::to_owned),
        title: v["title"].as_str().map(ToOwned::to_owned),
        worktree: v["worktree"].as_str().map(ToOwned::to_owned),
    })
}

fn event_payload(ev: &Value) -> &Value {
    if ev.get("payload").is_some_and(Value::is_object) {
        &ev["payload"]
    } else if ev.get("event").is_some_and(Value::is_object) {
        &ev["event"]
    } else {
        ev
    }
}

fn parse_ts(v: &Value) -> Option<DateTime<Utc>> {
    let payload = event_payload(v);
    let s = v["created_at"]
        .as_str()
        .or_else(|| payload["timestamp"].as_str())
        .or_else(|| v["timestamp"].as_str())?;
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn preview_args(tool_name: &str, raw: &str) -> String {
    let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let summary = match tool_name {
        "run_command" => v["command"]
            .as_str()
            .or_else(|| v["program"].as_str())
            .unwrap_or(raw)
            .to_string(),
        "read_file" | "write_file" | "edit_file" => v["path"].as_str().unwrap_or(raw).to_string(),
        "multi_edit" => {
            let n = v["edits"].as_array().map(Vec::len).unwrap_or(0);
            format!("{n} edits")
        }
        "subagent" => v["task"].as_str().unwrap_or(raw).to_string(),
        _ => raw.to_string(),
    };
    let one_line: String = summary
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .take(100)
        .collect();
    one_line
}

fn analyze_trace(meta: ThreadMeta, jsonl: &str, top: usize) -> Result<TraceReport> {
    let mut events: Vec<Value> = Vec::new();
    for (idx, line) in jsonl.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid JSON on line {}", idx + 1))?;
        events.push(val);
    }
    if events.is_empty() {
        bail!("trace contains no events");
    }

    let first_ts = parse_ts(&events[0]);
    let last_ts = parse_ts(events.last().unwrap());
    let total_span_secs = match (first_ts, last_ts) {
        (Some(a), Some(b)) => (b - a).num_milliseconds().max(0) as f64 / 1000.0,
        _ => 0.0,
    };

    struct InvInfo {
        ts: Option<DateTime<Utc>>,
        args_json: String,
    }

    let mut invoked_map: HashMap<String, InvInfo> = HashMap::new();
    let mut tool_spans: Vec<ToolCallSpan> = Vec::new();
    let mut tool_stats: BTreeMap<String, ToolStats> = BTreeMap::new();
    let mut step_usages: Vec<StepUsage> = Vec::new();

    // Track batches (consecutive tool_invoked before completions) to compute true wall-clock
    // tool time and step parallelism.
    let mut batches: Vec<Vec<String>> = Vec::new();
    let mut cur_batch: Vec<String> = Vec::new();
    let mut active_ids: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut comp_ts_by_id: HashMap<String, DateTime<Utc>> = HashMap::new();

    let mut tool_invoked = 0usize;
    let mut tool_completed = 0usize;
    let mut reasoning_chars = 0usize;
    let mut args_chars = 0usize;
    let mut output_chars = 0usize;

    for ev in &events {
        let payload = event_payload(ev);
        let kind = payload["type"].as_str().unwrap_or_default();
        let ts = parse_ts(ev);
        match kind {
            "tool_invoked" => {
                tool_invoked += 1;
                let call = &payload["call"];
                let cid = call["id"].as_str().unwrap_or_default().to_string();
                let name = call["name"].as_str().unwrap_or("unknown").to_string();
                let args_json = call["arguments_json"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                args_chars += args_json.len();

                if active_ids.is_empty() && !cur_batch.is_empty() {
                    batches.push(std::mem::take(&mut cur_batch));
                }
                if let Some(t) = ts {
                    active_ids.insert(cid.clone(), t);
                }
                cur_batch.push(cid.clone());

                let rc_len = payload["reasoning_content"]
                    .as_str()
                    .map(str::len)
                    .unwrap_or(0);
                reasoning_chars += rc_len;

                if let Some(u) = payload["usage"].as_object() {
                    let step = step_usages.len() + 1;
                    step_usages.push(StepUsage {
                        step,
                        prompt_tokens: u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
                        completion_tokens: u
                            .get("completion_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        cache_hit_tokens: u
                            .get("cache_hit_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        duration_ms: u.get("duration_ms").and_then(Value::as_u64).unwrap_or(0),
                        reasoning_chars: rc_len,
                        tool_name: name.clone(),
                    });
                }

                invoked_map.insert(cid, InvInfo { ts, args_json });
            }
            "tool_completed" => {
                tool_completed += 1;
                let res = &payload["result"];
                let cid = res["tool_call_id"].as_str().unwrap_or_default().to_string();
                let name = res["name"].as_str().unwrap_or("unknown").to_string();
                let output = res["output"].as_str().unwrap_or_default();
                let is_error = res["is_error"].as_bool().unwrap_or(false);
                output_chars += output.len();

                active_ids.remove(&cid);
                if let Some(t) = ts {
                    comp_ts_by_id.insert(cid.clone(), t);
                }

                let inv = invoked_map.get(&cid);
                let dur_secs = match (inv.and_then(|i| i.ts), ts) {
                    (Some(a), Some(b)) => (b - a).num_milliseconds().max(0) as f64 / 1000.0,
                    _ => 0.0,
                };

                let st = tool_stats.entry(name.clone()).or_default();
                st.count += 1;
                if is_error {
                    st.errors += 1;
                }
                st.total_secs += dur_secs;
                if dur_secs > st.max_secs {
                    st.max_secs = dur_secs;
                }

                tool_spans.push(ToolCallSpan {
                    index: tool_completed,
                    name: name.clone(),
                    duration_secs: dur_secs,
                    is_error,
                    output_bytes: output.len(),
                    args_preview: inv
                        .map(|i| preview_args(&name, &i.args_json))
                        .unwrap_or_default(),
                });
            }
            "assistant_message" => {
                if let Some(u) = payload["usage"].as_object() {
                    let step = step_usages.len() + 1;
                    step_usages.push(StepUsage {
                        step,
                        prompt_tokens: u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
                        completion_tokens: u
                            .get("completion_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        cache_hit_tokens: u
                            .get("cache_hit_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        duration_ms: u.get("duration_ms").and_then(Value::as_u64).unwrap_or(0),
                        reasoning_chars: payload["reasoning_summary"]
                            .as_str()
                            .map(str::len)
                            .unwrap_or(0),
                        tool_name: "final_answer".into(),
                    });
                }
            }
            _ => {}
        }
    }
    if !cur_batch.is_empty() {
        batches.push(cur_batch);
    }

    let parallel_steps = batches.iter().filter(|b| b.len() >= 2).count();
    let mut tool_wall_secs = 0.0;
    for batch in &batches {
        let start = batch
            .iter()
            .filter_map(|id| invoked_map.get(id).and_then(|i| i.ts))
            .min();
        let end = batch
            .iter()
            .filter_map(|id| comp_ts_by_id.get(id).copied())
            .max();
        if let (Some(a), Some(b)) = (start, end) {
            tool_wall_secs += (b - a).num_milliseconds().max(0) as f64 / 1000.0;
        }
    }

    let total_prompt_tokens: u64 = step_usages.iter().map(|s| s.prompt_tokens).sum();
    let total_cache_hit_tokens: u64 = step_usages.iter().map(|s| s.cache_hit_tokens).sum();
    let total_completion_tokens: u64 = step_usages.iter().map(|s| s.completion_tokens).sum();
    let peak_prompt_tokens = step_usages
        .iter()
        .map(|s| s.prompt_tokens)
        .max()
        .unwrap_or(0);
    let llm_duration_secs: f64 =
        step_usages.iter().map(|s| s.duration_ms).sum::<u64>() as f64 / 1000.0;
    let harness_overhead_secs = (total_span_secs - llm_duration_secs - tool_wall_secs).max(0.0);

    let mut low_cache_steps = 0usize;
    let mut prompt_drop_steps = 0usize;
    let mut prev_prompt = 0u64;
    for (idx, s) in step_usages.iter().enumerate() {
        if idx > 0 && s.prompt_tokens > 0 {
            let hit_pct = (s.cache_hit_tokens as f64 / s.prompt_tokens as f64) * 100.0;
            if hit_pct < 70.0 {
                low_cache_steps += 1;
            }
            if s.prompt_tokens + 500 < prev_prompt {
                prompt_drop_steps += 1;
            }
        }
        prev_prompt = s.prompt_tokens;
    }

    let bucket_defs: &[(&str, u64, u64)] = &[
        ("0k-50k", 0, 50_000),
        ("50k-150k", 50_000, 150_000),
        ("150k-250k", 150_000, 250_000),
        ("250k-350k", 250_000, 350_000),
        ("350k+", 350_000, u64::MAX),
    ];
    let mut buckets: Vec<BucketStats> = bucket_defs
        .iter()
        .map(|&(label, _, _)| BucketStats {
            label,
            steps: 0,
            comp_tokens: 0,
            duration_ms: 0,
            hit_pct_sum: 0.0,
        })
        .collect();
    for s in &step_usages {
        for (idx, &(_, lo, hi)) in bucket_defs.iter().enumerate() {
            if s.prompt_tokens >= lo && s.prompt_tokens < hi {
                let b = &mut buckets[idx];
                b.steps += 1;
                b.comp_tokens += s.completion_tokens;
                b.duration_ms += s.duration_ms;
                if s.prompt_tokens > 0 {
                    b.hit_pct_sum += (s.cache_hit_tokens as f64 / s.prompt_tokens as f64) * 100.0;
                }
                break;
            }
        }
    }
    buckets.retain(|b| b.steps > 0);

    let mut slowest_tools = tool_spans;
    slowest_tools.sort_by(|a, b| b.duration_secs.total_cmp(&a.duration_secs));
    slowest_tools.truncate(top);

    let mut slowest_llm = step_usages.clone();
    slowest_llm.sort_by_key(|s| std::cmp::Reverse(s.duration_ms));
    slowest_llm.truncate(top);

    Ok(TraceReport {
        meta,
        total_events: events.len(),
        total_span_secs,
        llm_steps: step_usages.len().max(batches.len()),
        parallel_steps,
        tool_invoked,
        tool_completed,
        llm_duration_secs,
        tool_wall_secs,
        harness_overhead_secs,
        total_prompt_tokens,
        total_cache_hit_tokens,
        total_completion_tokens,
        peak_prompt_tokens,
        low_cache_steps,
        prompt_drop_steps,
        reasoning_chars,
        args_chars,
        output_chars,
        buckets,
        tool_stats,
        slowest_tools,
        slowest_llm,
    })
}

impl TraceReport {
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str("=== Dive Trace Diagnostics ===\n");
        if let Some(ref title) = self.meta.title {
            out.push_str(&format!("Title:        {title}\n"));
        }
        if let Some(ref id) = self.meta.id {
            out.push_str(&format!("Thread ID:    {id}\n"));
        }
        if let Some(ref wt) = self.meta.worktree {
            out.push_str(&format!("Worktree:     {wt}\n"));
        }
        let parallel_pct = if self.llm_steps > 0 {
            (self.parallel_steps as f64 / self.llm_steps as f64) * 100.0
        } else {
            0.0
        };
        out.push_str(&format!(
            "Span:         {:.1}s ({:.2} min) | Events: {} | Steps: {} ({} parallel, {:.1}%)\n",
            self.total_span_secs,
            self.total_span_secs / 60.0,
            self.total_events,
            self.llm_steps,
            self.parallel_steps,
            parallel_pct
        ));
        out.push_str(&format!(
            "Tools:        {} invoked, {} completed\n",
            self.tool_invoked, self.tool_completed
        ));

        let denom = self.total_span_secs.max(0.001);
        out.push_str("\n--- Wall-Clock Breakdown ---\n");
        out.push_str(&format!(
            "  LLM inference:    {:7.1}s ({:5.2} min, {:5.1}%)\n",
            self.llm_duration_secs,
            self.llm_duration_secs / 60.0,
            (self.llm_duration_secs / denom) * 100.0
        ));
        out.push_str(&format!(
            "  Tool execution:   {:7.1}s ({:5.2} min, {:5.1}%)\n",
            self.tool_wall_secs,
            self.tool_wall_secs / 60.0,
            (self.tool_wall_secs / denom) * 100.0
        ));
        out.push_str(&format!(
            "  Harness/IPC:      {:7.1}s ({:5.2} min, {:5.1}%)\n",
            self.harness_overhead_secs,
            self.harness_overhead_secs / 60.0,
            (self.harness_overhead_secs / denom) * 100.0
        ));

        let cache_pct = if self.total_prompt_tokens > 0 {
            (self.total_cache_hit_tokens as f64 / self.total_prompt_tokens as f64) * 100.0
        } else {
            0.0
        };
        let tok_per_sec = if self.llm_duration_secs > 0.0 {
            self.total_completion_tokens as f64 / self.llm_duration_secs
        } else {
            0.0
        };
        out.push_str("\n--- Token & KV-Cache Health ---\n");
        out.push_str(&format!(
            "  Prompt tokens:     {} (cache hit: {} = {:.2}%, peak: {})\n",
            self.total_prompt_tokens,
            self.total_cache_hit_tokens,
            cache_pct,
            self.peak_prompt_tokens
        ));
        out.push_str(&format!(
            "  Cache anomalies:   {} low-cache (<70%) steps, {} prompt-drop steps\n",
            self.low_cache_steps, self.prompt_drop_steps
        ));
        out.push_str(&format!(
            "  Completion tokens: {} ({:.1} tok/s avg | reasoning={} chars, args={} chars, tool_out={} chars)\n",
            self.total_completion_tokens,
            tok_per_sec,
            self.reasoning_chars,
            self.args_chars,
            self.output_chars
        ));

        if !self.buckets.is_empty() {
            out.push_str("\n--- Decode Throughput by Context Size ---\n");
            for b in &self.buckets {
                let secs = b.duration_ms as f64 / 1000.0;
                let tps = if secs > 0.0 {
                    b.comp_tokens as f64 / secs
                } else {
                    0.0
                };
                let avg_hit = b.hit_pct_sum / b.steps.max(1) as f64;
                out.push_str(&format!(
                    "  {:9}: {:3} steps | cache {:5.2}% | {:7} tok in {:5.1}s -> {:5.1} tok/s\n",
                    b.label, b.steps, avg_hit, b.comp_tokens, secs, tps
                ));
            }
        }

        if !self.tool_stats.is_empty() {
            out.push_str("\n--- Tool Usage Breakdown ---\n");
            let mut rows: Vec<(&String, &ToolStats)> = self.tool_stats.iter().collect();
            rows.sort_by(|a, b| b.1.total_secs.total_cmp(&a.1.total_secs));
            for (name, st) in rows {
                let avg = st.total_secs / st.count.max(1) as f64;
                out.push_str(&format!(
                    "  {:14}: {:4} calls ({:2} err) | total {:7.1}s | avg {:5.2}s | max {:5.1}s\n",
                    name, st.count, st.errors, st.total_secs, avg, st.max_secs
                ));
            }
        }

        if !self.slowest_tools.is_empty() {
            out.push_str(&format!(
                "\n--- Top {} Slowest Tool Calls ---\n",
                self.slowest_tools.len()
            ));
            for t in &self.slowest_tools {
                let err_tag = if t.is_error { " [ERR]" } else { "" };
                out.push_str(&format!(
                    "  #{:3} {:6.1}s [{:11}]{err_tag} out={:6}B | {}\n",
                    t.index, t.duration_secs, t.name, t.output_bytes, t.args_preview
                ));
            }
        }

        if !self.slowest_llm.is_empty() {
            out.push_str(&format!(
                "\n--- Top {} Slowest LLM Steps ---\n",
                self.slowest_llm.len()
            ));
            for s in &self.slowest_llm {
                out.push_str(&format!(
                    "  Step {:3}: {:5.1}s | prompt={:7} | comp={:5} (rc={}c) -> {}\n",
                    s.step,
                    s.duration_ms as f64 / 1000.0,
                    s.prompt_tokens,
                    s.completion_tokens,
                    s.reasoning_chars,
                    s.tool_name
                ));
            }
        }
        out
    }

    pub fn to_json(&self) -> Value {
        let cache_pct = if self.total_prompt_tokens > 0 {
            (self.total_cache_hit_tokens as f64 / self.total_prompt_tokens as f64) * 100.0
        } else {
            0.0
        };
        json!({
            "thread_id": self.meta.id,
            "title": self.meta.title,
            "worktree": self.meta.worktree,
            "total_events": self.total_events,
            "total_span_secs": self.total_span_secs,
            "llm_steps": self.llm_steps,
            "parallel_steps": self.parallel_steps,
            "tool_invoked": self.tool_invoked,
            "tool_completed": self.tool_completed,
            "llm_duration_secs": self.llm_duration_secs,
            "tool_wall_secs": self.tool_wall_secs,
            "harness_overhead_secs": self.harness_overhead_secs,
            "total_prompt_tokens": self.total_prompt_tokens,
            "total_cache_hit_tokens": self.total_cache_hit_tokens,
            "cache_hit_pct": cache_pct,
            "peak_prompt_tokens": self.peak_prompt_tokens,
            "low_cache_steps": self.low_cache_steps,
            "prompt_drop_steps": self.prompt_drop_steps,
            "total_completion_tokens": self.total_completion_tokens,
            "tools": self.tool_stats.iter().map(|(k, v)| (k.clone(), json!({
                "count": v.count,
                "errors": v.errors,
                "total_secs": v.total_secs,
                "max_secs": v.max_secs,
            }))).collect::<serde_json::Map<String, Value>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_jsonl_trace_metrics_and_cache_rate() {
        let jsonl = r#"{"seq":1,"created_at":"2026-12-16T09:00:00Z","payload":{"type":"user_message","content":"hi"}}
{"seq":2,"created_at":"2026-12-16T09:00:05Z","payload":{"type":"tool_invoked","call":{"id":"c1","name":"run_command","arguments_json":"{\"command\":\"cargo test\"}"},"reasoning_content":"checking tests","usage":{"prompt_tokens":1000,"completion_tokens":200,"cache_hit_tokens":900,"duration_ms":5000}}}
{"seq":3,"created_at":"2026-12-16T09:00:15Z","payload":{"type":"tool_completed","result":{"tool_call_id":"c1","name":"run_command","output":"ok","is_error":false}}}
"#;
        let report = analyze_trace(
            ThreadMeta {
                id: Some("t-1".into()),
                title: Some("Sample".into()),
                worktree: None,
            },
            jsonl,
            5,
        )
        .unwrap();
        assert_eq!(report.llm_steps, 1);
        assert_eq!(report.tool_invoked, 1);
        assert_eq!(report.tool_completed, 1);
        assert!((report.total_span_secs - 15.0).abs() < 0.01);
        assert!((report.tool_wall_secs - 10.0).abs() < 0.01);
        assert!((report.llm_duration_secs - 5.0).abs() < 0.01);
        assert_eq!(report.total_prompt_tokens, 1000);
        assert_eq!(report.total_cache_hit_tokens, 900);
        assert!(report.render_text().contains("90.00%"));
    }

    #[test]
    fn analyzes_bare_thread_event_jsonl_without_wrapper() {
        let jsonl = r#"{"type":"user_message","content":"hi","timestamp":"2026-12-16T09:00:00Z"}
{"type":"tool_invoked","call":{"id":"c1","name":"read_file","arguments_json":"{\"path\":\"src/main.rs\"}"},"reasoning_content":"reading","usage":{"prompt_tokens":500,"completion_tokens":100,"cache_hit_tokens":400,"duration_ms":2000},"timestamp":"2026-12-16T09:00:02Z"}
{"type":"tool_completed","result":{"tool_call_id":"c1","name":"read_file","output":"fn main() {}","is_error":false},"timestamp":"2026-12-16T09:00:03Z"}
"#;
        let report = analyze_trace(
            ThreadMeta {
                id: None,
                title: None,
                worktree: None,
            },
            jsonl,
            5,
        )
        .unwrap();
        assert_eq!(report.llm_steps, 1);
        assert_eq!(report.tool_invoked, 1);
        assert_eq!(report.tool_completed, 1);
        assert!((report.total_span_secs - 3.0).abs() < 0.01);
        assert!((report.tool_wall_secs - 1.0).abs() < 0.01);
        assert_eq!(report.total_cache_hit_tokens, 400);
    }
}
