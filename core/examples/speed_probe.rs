//! 下载速度曲线探针：复现「前几秒快、后续变慢」这类退化。
//!
//! 用法（release，debug 数字无意义）：
//!   cargo run --release -p felldl-core --example speed_probe -- <URL> <保存目录> [连接数]
//!
//! 每 250ms 采样一次 `downloaded`，打印瞬时速度（按 1s 滑动窗口算），
//! 最后给出分位数与「前半程 vs 后半程」的平均速度，便于判断是否在衰减。

use felldl_core::engine::Engine;
use felldl_core::model::AddTaskRequest;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("需要 URL");
    let dir = args.next().expect("需要保存目录");
    let conns: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(8);

    let root = std::env::temp_dir().join(format!("felldl-probe-{}", std::process::id()));
    let engine = Engine::new(&root)?;
    engine.spawn_background();

    let started = Instant::now();
    let id = engine
        .add(AddTaskRequest {
            url,
            save_dir: Some(dir),
            connections: Some(conns),
            ..Default::default()
        })
        .await?;

    let mut samples: VecDeque<(Instant, u64)> = VecDeque::new();
    let mut speeds: Vec<f64> = Vec::new();
    let mut last_print = Instant::now();
    let mut last_dl = 0u64;

    loop {
        let t = engine.get(&id).expect("任务消失");
        let now = Instant::now();
        samples.push_back((now, t.downloaded));
        // 只保留最近 1s 的样本作为滑动窗口
        while samples.len() > 2 && now.duration_since(samples[0].0) > Duration::from_secs(1) {
            samples.pop_front();
        }
        if now.duration_since(last_print) >= Duration::from_millis(500) {
            let (t0, d0) = *samples.front().unwrap();
            let dt = now.duration_since(t0).as_secs_f64();
            let mbps = if dt > 0.05 {
                (t.downloaded.saturating_sub(d0)) as f64 / dt / 1_048_576.0
            } else {
                0.0
            };
            if t.state == felldl_core::model::TaskState::Downloading {
                speeds.push(mbps);
            }
            println!(
                "{:7.2}s  {:8.1} MiB  {:7.2} MiB/s  {:?}",
                started.elapsed().as_secs_f64(),
                t.downloaded as f64 / 1_048_576.0,
                mbps,
                t.state
            );
            last_print = now;
            last_dl = t.downloaded;
        }
        if t.state.is_terminal() {
            println!("完成：{:?} 错误={:?}", t.state, t.error);
            println!(
                "耗时 {:.2}s，总量 {} 字节",
                started.elapsed().as_secs_f64(),
                last_dl
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    if !speeds.is_empty() {
        let n = speeds.len();
        let head: f64 = speeds[..n / 3].iter().sum::<f64>() / (n / 3).max(1) as f64;
        let tail: f64 = speeds[n * 2 / 3..].iter().sum::<f64>() / (n - n * 2 / 3).max(1) as f64;
        let mut sorted = speeds.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "速度分位：p10={:.2} p50={:.2} p90={:.2} | 前 1/3 均值={:.2} 后 1/3 均值={:.2} MiB/s",
            sorted[n / 10],
            sorted[n / 2],
            sorted[n * 9 / 10],
            head,
            tail
        );
    }
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}
