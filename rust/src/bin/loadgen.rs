//! Open-loop load generator: requests start on a fixed schedule whether or not earlier ones have finished,
//! and latency is measured from the scheduled start, so a slow server cannot hide queueing delay.
//!
//! env: URL, RATE (req/s), DURATION_S, WARMUP_S, BODIES="path:weight,path:weight", API_KEY,
//!      MAX_IN_FLIGHT, TIMEOUT_S. Prints one JSON object.
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use bytes::Bytes;
use serde_json::json;
use tokio::time::Instant;

struct Sample {
    first_byte_us: u32,
    total_us: u32,
    bytes: u32,
    chunks: u32,
    ok: bool,
}

fn env_or(name: &str, fallback: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| fallback.to_string())
}

fn percentiles(values: &mut [u32]) -> serde_json::Value {
    values.sort_unstable();
    let at = |q: f64| -> f64 {
        if values.is_empty() {
            return 0.0;
        }
        let i = ((values.len() as f64 * q).ceil() as usize).clamp(1, values.len()) - 1;
        values[i] as f64 / 1000.0
    };
    json!({"p50": at(0.50), "p90": at(0.90), "p99": at(0.99), "p999": at(0.999), "max": at(1.0)})
}

async fn one(
    client: &reqwest::Client,
    url: &str,
    key: &str,
    body: Bytes,
    scheduled: Instant,
) -> Sample {
    let mut sample = Sample {
        first_byte_us: 0,
        total_us: 0,
        bytes: 0,
        chunks: 0,
        ok: false,
    };
    let sent = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-api-key", key)
        .body(body)
        .send()
        .await;
    if let Ok(mut response) = sent {
        let status_ok = response.status().is_success();
        let mut clean = true;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if sample.chunks == 0 {
                        sample.first_byte_us = scheduled.elapsed().as_micros() as u32;
                    }
                    sample.chunks += 1;
                    sample.bytes += chunk.len() as u32;
                }
                Ok(None) => break,
                Err(_) => {
                    clean = false;
                    break;
                }
            }
        }
        sample.ok = status_ok && clean && sample.bytes > 0;
    }
    sample.total_us = scheduled.elapsed().as_micros() as u32;
    sample
}

#[tokio::main]
async fn main() {
    let url: &'static str = env_or("URL", "http://127.0.0.1:8080/v1/messages").leak();
    let key: &'static str = env_or("API_KEY", "bench-key").leak();
    let rate: f64 = env_or("RATE", "1000").parse().expect("RATE");
    let duration = Duration::from_secs_f64(env_or("DURATION_S", "10").parse().expect("DURATION_S"));
    let warmup = Duration::from_secs_f64(env_or("WARMUP_S", "2").parse().expect("WARMUP_S"));
    let max_in_flight: u64 = env_or("MAX_IN_FLIGHT", "50000")
        .parse()
        .expect("MAX_IN_FLIGHT");
    let timeout = Duration::from_secs_f64(env_or("TIMEOUT_S", "60").parse().expect("TIMEOUT_S"));

    let mut cycle: Vec<Bytes> = Vec::new();
    for spec in env_or("BODIES", "bench/small.json:1").split(',') {
        let (path, weight) = spec
            .rsplit_once(':')
            .expect("BODIES entries are path:weight");
        let body = Bytes::from(std::fs::read(path).expect("read body"));
        cycle.extend(std::iter::repeat_n(body, weight.parse().expect("weight")));
    }
    // Spread the classes through the cycle instead of sending each class in one burst.
    let n = cycle.len();
    let cycle: Vec<Bytes> = (0..n).map(|i| cycle[(i * 7919) % n].clone()).collect();

    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(usize::MAX)
        .timeout(timeout)
        .build()
        .expect("client");
    let in_flight = Arc::new(AtomicU64::new(0));
    let peak = Arc::new(AtomicU64::new(0));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Sample>();
    let total = ((warmup + duration).as_secs_f64() * rate) as u64;
    let warmup_count = (warmup.as_secs_f64() * rate) as u64;
    let start = Instant::now() + Duration::from_millis(50);
    let mut dropped = 0u64;
    for i in 0..total {
        let scheduled = start + Duration::from_secs_f64(i as f64 / rate);
        tokio::time::sleep_until(scheduled).await;
        let measured = i >= warmup_count;
        let now_in_flight = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
        if now_in_flight > max_in_flight {
            in_flight.fetch_sub(1, Ordering::Relaxed);
            dropped += measured as u64;
            continue;
        }
        peak.fetch_max(now_in_flight, Ordering::Relaxed);
        let (client, tx, in_flight) = (client.clone(), tx.clone(), in_flight.clone());
        let body = cycle[(i % n as u64) as usize].clone();
        tokio::spawn(async move {
            let sample = one(&client, url, key, body, scheduled).await;
            in_flight.fetch_sub(1, Ordering::Relaxed);
            if measured {
                let _ = tx.send(sample);
            }
        });
    }
    drop(tx);
    let (mut first, mut whole) = (Vec::new(), Vec::new());
    let (mut ok, mut errors, mut bytes, mut chunks) = (0u64, 0u64, 0u64, 0u64);
    while let Some(sample) = rx.recv().await {
        if sample.ok {
            ok += 1;
            bytes += sample.bytes as u64;
            chunks += sample.chunks as u64;
            first.push(sample.first_byte_us);
            whole.push(sample.total_us);
        } else {
            errors += 1;
        }
    }
    println!(
        "{}",
        json!({
            "rate": rate,
            "scheduled": total - warmup_count,
            "ok": ok,
            "errors": errors,
            "dropped": dropped,
            "peak_in_flight": peak.load(Ordering::Relaxed),
            "mean_bytes": bytes.checked_div(ok).unwrap_or(0),
            "mean_chunks": if ok > 0 { chunks as f64 / ok as f64 } else { 0.0 },
            "first_byte_ms": percentiles(&mut first),
            "total_ms": percentiles(&mut whole),
        })
    );
}
