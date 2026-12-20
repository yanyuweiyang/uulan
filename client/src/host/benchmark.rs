//! Local measurement: no listener, no persisted pixels.
use super::{
    capture::Capture,
    displays,
    encoder::{EncStats, Encoder, Output},
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    sync::{atomic::AtomicU32, Arc, Mutex},
    time::{Duration, Instant},
};
use uulan_core::net::now_us;
use uulan_host_core::stats::StageSampler;
fn summary(s: &mut StageSampler) -> Value {
    let t = s.take();
    json!({"n":t.count,"avg":t.avg_us,"p50":t.p50_us,"p95":t.p95_us,"p99":t.p99_us,"max":t.max_us})
}
pub fn run(args: &[String]) -> Result<()> {
    let arg = |i: usize, default: &'static str| args.get(i).map(String::as_str).unwrap_or(default);
    let secs = arg(0, "10").parse::<u64>()?;
    let fps = arg(1, "144").parse::<u32>()?;
    let height = arg(2, "0").parse::<u32>()?;
    let codec = arg(3, "hevc");
    let mode = arg(4, "auto");
    ensure!(
        args.len() <= 5
            && (1..=120).contains(&secs)
            && (1..=240).contains(&fps)
            && (height == 0 || (240..=8192).contains(&height))
            && matches!(codec, "hevc" | "h264")
            && matches!(mode, "auto" | "wgc"),
        "expected seconds 1..120, fps 1..240, height 0 or 240..8192, hevc|h264, auto|wgc"
    );
    super::process_setup();
    super::open_log_named("host-benchmark.log");
    let _com = crate::win::ComGuard::init();
    let _mf = crate::win::MfGuard::startup()?;
    let ds = displays::all();
    let d = ds.first().context("no display")?;
    let mut cap = Capture::open(d, mode == "wgc")?;
    let (nw, nh) = cap.native;
    let h = if height == 0 { nh } else { height.min(nh) } & !1;
    let w = (nw * h / nh) & !1;
    let sample = || StageSampler::new((secs as usize + 2) * fps as usize);
    let stats = Arc::new(EncStats::default());
    *stats.times.lock().unwrap() = sample();
    let output = Arc::new(Mutex::new(sample()));
    let sink = output.clone();
    let out: Output = Arc::new(move |frame| {
        let elapsed = now_us().saturating_sub(frame.capture_us);
        sink.lock().unwrap().record(elapsed);
    });
    let enc = Encoder::new(
        &cap.device,
        cap.vendor,
        w,
        h,
        fps,
        50_000,
        codec == "hevc",
        false,
        cap.software,
        Arc::new(AtomicU32::new(1)),
        out,
        stats.clone(),
    )?;
    let (w, h) = (enc.width, enc.height);
    let (mut acquire, mut ready, mut convert) = (sample(), sample(), sample());
    let (mut fresh, mut submitted, mut blocked) = (0, 0, 0);
    let start = Instant::now();
    let period = Duration::from_secs_f64(1.0 / fps as f64);
    let mut due = start;
    let end = start + Duration::from_secs(secs);
    while due < end {
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        let tick = Instant::now();
        if tick >= end {
            break;
        }
        due += period;
        while due <= tick {
            due += period;
        }
        let changed = cap.acquire(0)?.is_some();
        acquire.record(tick.elapsed().as_micros() as u64);
        if !changed && !cap.has_image() {
            continue;
        }
        let wait = Instant::now();
        let ok = enc.wait_ready(Duration::from_millis(2));
        ready.record(wait.elapsed().as_micros() as u64);
        if !ok {
            blocked += 1;
            continue;
        }
        // Repeated and fresh frames share the same clock origin, immediately before conversion.
        let t = now_us();
        if enc.software {
            let nv = cap.convert_cpu(w, h)?;
            convert.record(now_us() - t);
            enc.submit_nv12(nv, t)?;
        } else {
            let tex = cap.convert(w, h, enc.chroma_444)?;
            convert.record(now_us() - t);
            enc.submit(&tex, t)?;
        }
        submitted += 1;
        if changed {
            fresh += 1;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let name = enc.name.clone();
    let hevc = enc.hevc;
    drop(enc);
    let pipeline = summary(&mut output.lock().unwrap());
    let completed = pipeline["n"].as_u64().unwrap_or_default();
    ensure!(
        completed > 0,
        "no encoded output; check interactive desktop"
    );
    let report = json!({
        "display": d.name, "capture": cap.setup, "encoder": name, "hevc": hevc,
        "width": w, "height": h, "fps_target": fps, "elapsed_s": elapsed,
        "submitted": submitted, "fresh": fresh, "repeated": submitted-fresh,
        "blocked": blocked, "completed": completed, "output_fps": completed as f64/elapsed,
        "single_pass_requested": std::env::var("UULAN_NVENC_SINGLE_PASS").as_deref() == Ok("1"),
        "acquire_us": summary(&mut acquire), "wait_ready_us": summary(&mut ready),
        "convert_submit_us": summary(&mut convert),
        "encode_us": summary(&mut stats.times.lock().unwrap()), "convert_to_output_us": pipeline
    });
    super::log(format!("benchmark {report}"));
    println!("{report}");
    Ok(())
}
