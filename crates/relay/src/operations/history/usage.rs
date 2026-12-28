//! Accumulate all rankings and trend buckets together. Keep only one accumulator
//! per distinct ID plus 24 buckets, independent of the number of requests.

use rusqlite::{Connection, Result, Row, ToSql};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Default)]
struct Average {
    sum: i128,
    count: u64,
}

impl Average {
    fn add(&mut self, value: Option<i64>) {
        if let Some(value) = value {
            self.sum += i128::from(value);
            self.count += 1;
        }
    }

    fn value(&self) -> Option<f64> {
        match self.count {
            0 => None,
            count => Some(self.sum as f64 / count as f64),
        }
    }
}

struct Sample {
    inference: bool,
    failed: bool,
    input: Option<i64>,
    output: Option<i64>,
    reasoning: Option<i64>,
    total: Option<i64>,
    cached: Option<i64>,
    first: Option<i64>,
    delta: Option<i64>,
    elapsed: Option<i64>,
}

// Match SQL SUM: no observations is NULL, a measured zero stays zero, and
// overflow fails the query instead of wrapping or returning partial totals.
fn add(sum: &mut Option<i64>, value: Option<i64>) -> Result<()> {
    if let Some(value) = value {
        *sum = Some(
            sum.unwrap_or(0)
                .checked_add(value)
                .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, value))?,
        );
    }
    Ok(())
}

#[derive(Default)]
struct Tokens {
    input: Option<i64>,
    output: Option<i64>,
    reasoning: Option<i64>,
    total: Option<i64>,
    known: u64,
    reasoning_known: u64,
    cached: Option<i64>,
    cache_input: Option<i64>,
    cache_known: u64,
}

impl Tokens {
    fn observe(&mut self, sample: &Sample) -> Result<()> {
        add(&mut self.input, sample.input)?;
        add(&mut self.output, sample.output)?;
        add(&mut self.total, sample.total)?;
        self.known += u64::from(sample.total.is_some());
        if sample.inference && sample.reasoning.is_some() {
            add(&mut self.reasoning, sample.reasoning)?;
            self.reasoning_known += 1;
        }
        if sample.inference && sample.cached.is_some() {
            add(&mut self.cached, sample.cached)?;
            add(&mut self.cache_input, sample.input)?;
            self.cache_known += 1;
        }
        Ok(())
    }

    fn fields(&self) -> Value {
        let rate = self
            .cached
            .zip(self.cache_input)
            .filter(|(_, input)| *input > 0)
            .map(|(cache, input)| cache as f64 / input as f64);
        json!({
            "inputTokens":self.input, "outputTokens":self.output, "totalTokens":self.total,
            "reasoningOutputTokens":self.reasoning, "reasoningKnownRequests":self.reasoning_known,
            "usageKnownRequests":self.known, "cachedInputTokens":self.cached,
            "cacheKnownInputTokens":self.cache_input, "cacheKnownRequests":self.cache_known,
            "cacheHitRate":rate
        })
    }
}

#[derive(Default)]
struct Ranking {
    latest: Option<(i64, String, String)>,
    count: u64,
    failed: u64,
    tokens: Tokens,
    first: Average,
    delta: Average,
    elapsed: Average,
}

#[derive(Default)]
struct Rankings(HashMap<String, Ranking>);

impl Rankings {
    fn observe(
        &mut self,
        id: &str,
        name: Option<&str>,
        at: i64,
        request: &str,
        sample: &Sample,
    ) -> Result<()> {
        let rank = match self.0.get_mut(id) {
            Some(rank) => rank,
            None => self.0.entry(id.to_owned()).or_default(),
        };
        // Latest non-NULL snapshot within the filter, including deleted entities.
        if let Some(name) = name {
            let latest = rank
                .latest
                .get_or_insert_with(|| (at, request.to_owned(), name.to_owned()));
            if (at, request) > (latest.0, latest.1.as_str()) {
                latest.0 = at;
                request.clone_into(&mut latest.1);
                name.clone_into(&mut latest.2);
            }
        }
        rank.count += 1;
        rank.failed += u64::from(sample.failed);
        if sample.inference {
            rank.first.add(sample.first);
            rank.delta.add(sample.delta);
            rank.elapsed.add(sample.elapsed);
        }
        rank.tokens.observe(sample)
    }

    fn rows(self, model: bool) -> Vec<Value> {
        let mut rows: Vec<_> = self.0.into_iter().collect();
        rows.sort_unstable_by(|(a, x), (b, y)| {
            y.tokens.total.cmp(&x.tokens.total).then_with(|| a.cmp(b))
        });
        rows.into_iter()
            .map(|(id, rank)| {
                let mut row = rank.tokens.fields();
                row["name"] = if model {
                    (!id.is_empty()).then_some(id.as_str()).into()
                } else {
                    rank.latest.map(|(_, _, name)| name).into()
                };
                row["id"] = id.into();
                row["requestCount"] = rank.count.into();
                row["failedRequests"] = rank.failed.into();
                row["averageFirstResponseMs"] = rank.first.value().into();
                row["averageModelFirstResponseMs"] = rank.delta.value().into();
                row["averageTotalMs"] = rank.elapsed.value().into();
                row
            })
            .collect()
    }
}

#[derive(Default)]
struct Bucket {
    count: u64,
    succeeded: u64,
    rejected: u64,
    inference: u64,
    tokens: Tokens,
}

// Fold the summary into the existing ranking/trend scan. Management
// durations count, but only inference rows contribute token/first-output data.
#[derive(Default)]
struct Summary {
    total: u64,
    succeeded: u64,
    failed: u64,
    rejected: u64,
    cancelled: u64,
    running: u64,
    queued: u64,
    timed_out: u64,
    full: u64,
    inference: u64,
    inference_ok: u64,
    inference_failed: u64,
    tokens: Tokens,
    duration: Average,
    wait: Average,
    first: Average,
    delta: Average,
    elapsed: Average,
}
impl Summary {
    fn observe(&mut self, row: &Row<'_>, status: &str, sample: &Sample) -> Result<()> {
        self.total += 1;
        match status {
            "succeeded" => self.succeeded += 1,
            "failed" => self.failed += 1,
            "rejected" => self.rejected += 1,
            "cancelled" | "interrupted" => self.cancelled += 1,
            "running" => self.running += 1,
            "queued" => self.queued += 1,
            "timed_out" => self.timed_out += 1,
            _ => {}
        }
        if matches!(status, "succeeded" | "failed") {
            self.duration.add(row.get(16)?);
        }
        self.wait.add(row.get(17)?);
        self.full += u64::from(matches!(
            row.get_ref(18)?.as_str_or_null()?,
            Some("QUEUE_FULL" | "RPC_QUEUE_FULL")
        ));
        if sample.inference {
            self.inference += 1;
            self.inference_ok += u64::from(
                status == "succeeded"
                    && !matches!(
                        row.get_ref(19)?.as_str_or_null()?,
                        Some("queued" | "in_progress")
                    ),
            );
            self.inference_failed += u64::from(sample.failed);
            self.first.add(sample.first);
            self.delta.add(sample.delta);
            self.elapsed.add(sample.elapsed);
            self.tokens.observe(sample)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Usage {
    summary: Summary,
    accounts: Rankings,
    keys: Rankings,
    models: Rankings,
    trend: [Bucket; 24],
}

impl Usage {
    pub(super) fn summary(&self) -> Value {
        let s = &self.summary;
        let mut value = json!({
            "total":s.total, "succeeded":s.succeeded,"failed":s.failed,"rejected":s.rejected,
            "cancelled":s.cancelled,"running":s.running,"queued":s.queued,"timedOut":s.timed_out,
            "queueFull":s.full,"averageMs":s.duration.value(),"averageWaitMs":s.wait.value(),
            "inferenceRequests":s.inference,"inferenceSucceeded":s.inference_ok,"inferenceFailed":s.inference_failed,
            "averageFirstResponseMs":s.first.value(),"averageTotalMs":s.elapsed.value(),"averageModelFirstResponseMs":s.delta.value()
        });
        if let (Value::Object(fields), Value::Object(tokens)) = (&mut value, s.tokens.fields()) {
            fields.extend(tokens);
        }
        value
    }
    fn observe(&mut self, row: &Row<'_>, from: i64, bucket_ms: i64) -> Result<()> {
        let at: i64 = row.get(0)?;
        let request = row.get_ref(1)?.as_str_or_null()?.unwrap_or_default();
        let status = row.get_ref(2)?.as_str()?;
        let sample = Sample {
            inference: row.get_ref(3)?.as_str()? == "inference",
            failed: status == "failed",
            input: row.get(4)?,
            output: row.get(5)?,
            reasoning: row.get(20)?,
            total: row.get(6)?,
            cached: row.get(7)?,
            first: row.get(8)?,
            delta: row.get(9)?,
            elapsed: row.get(10)?,
        };
        self.summary.observe(row, status, &sample)?;
        for (ranks, index) in [(&mut self.accounts, 11), (&mut self.keys, 13)] {
            if let Some(id) = row.get_ref(index)?.as_str_or_null()? {
                ranks.observe(
                    id,
                    row.get_ref(index + 1)?.as_str_or_null()?,
                    at,
                    request,
                    &sample,
                )?;
            }
        }
        let bucket = &mut self.trend[((at - from) / bucket_ms).min(23) as usize];
        bucket.count += 1;
        bucket.succeeded += u64::from(status == "succeeded");
        bucket.rejected += u64::from(status == "rejected");
        if sample.inference {
            let model = row.get_ref(15)?.as_str_or_null()?.unwrap_or_default();
            self.models.observe(model, None, at, request, &sample)?;
            bucket.inference += 1;
            bucket.tokens.observe(&sample)?;
        }
        Ok(())
    }

    pub(super) fn read(
        db: &Connection,
        filter: &str,
        bind: &[&dyn ToSql],
        from: i64,
        bucket_ms: i64,
    ) -> Result<Self> {
        let mut statement = db.prepare(&format!(
            "SELECT started_at,id,status,kind,input_tokens,output_tokens,input_tokens+output_tokens,
             cached_input_tokens,first_response_ms,first_delta_ms,MAX(0,finished_at-started_at),
             account_id,account_name,key_id,key_name,model,duration_ms,wait_ms,error_code,model_outcome,reasoning_output_tokens FROM retained_requests WHERE {filter}"
        ))?;
        let mut rows = statement.query(bind)?;
        let mut usage = Self::default();
        while let Some(row) = rows.next()? {
            usage.observe(row, from, bucket_ms)?;
        }
        Ok(usage)
    }

    pub(super) fn attach(self, result: &mut Value, from: i64, end: i64, bucket_ms: i64) {
        result["accountUsage"] = self.accounts.rows(false).into();
        result["keyUsage"] = self.keys.rows(false).into();
        result["modelUsage"] = self.models.rows(true).into();
        result["trend"] = Value::Array(
            self.trend
                .into_iter()
                .enumerate()
                .map(|(i, bucket)| {
                    let mut row = bucket.tokens.fields();
                    row["startedAt"] = from
                        .saturating_add((i as i64).saturating_mul(bucket_ms))
                        .min(end)
                        .into();
                    row["count"] = bucket.count.into();
                    row["succeeded"] = bucket.succeeded.into();
                    row["rejected"] = bucket.rejected.into();
                    row["inferenceRequests"] = bucket.inference.into();
                    row
                })
                .collect(),
        );
    }
}
