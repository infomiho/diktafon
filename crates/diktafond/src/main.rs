use anyhow::Result;

fn main() -> Result<()> {
    // ggml's Metal backend asserts on residency-set teardown (seen at exit and
    // guarded there with _exit); disabling residency sets avoids the whole
    // class, including model drops from idle unload. Must precede Metal init;
    // safe: no other threads exist yet.
    unsafe { std::env::set_var("GGML_METAL_NO_RESIDENCY", "1") };
    // `diktafond --polish-file <txt>`: run one polish pass over a transcript
    // and report the sizes, for measuring the polish stage (its cost dominates
    // the wait) without recording audio.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--polish-file") {
        return polish_file(args.get(1).map(String::as_str));
    }
    if args.first().is_some_and(|a| a == "--apple-availability") {
        println!("{}", diktafond::apple_intelligence::availability().label());
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "--fetch-models") {
        return fetch_models(&args[1..]);
    }
    diktafond::daemon::run(
        &diktafon_protocol::models_dir(),
        &diktafon_protocol::socket_path(),
    )
}

/// How often `--fetch-models` reports progress while bytes arrive.
const FETCH_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// `diktafond --fetch-models <transcription> [polishing]`: download a model
/// selection without loading it, so the client can provision a language
/// while the resident daemon keeps serving another one. Prints
/// `progress <downloaded_bytes> <total_bytes>` lines for the client to read.
fn fetch_models(args: &[String]) -> Result<()> {
    use anyhow::Context;
    let transcription = args
        .first()
        .context("usage: --fetch-models <transcription> [polishing]")?;
    let selection = diktafon_protocol::ModelSelection {
        transcription: transcription.clone(),
        polishing: args.get(1).cloned().unwrap_or_default(),
    };
    let mut last_report: Option<std::time::Instant> = None;
    diktafond::manifest::fetch_selection(
        &diktafon_protocol::models_dir(),
        &selection,
        &mut |downloaded_bytes, total_bytes| {
            let finished = downloaded_bytes == total_bytes;
            let due = last_report.is_none_or(|at| at.elapsed() >= FETCH_REPORT_INTERVAL);
            if due || finished {
                println!("progress {downloaded_bytes} {total_bytes}");
                last_report = Some(std::time::Instant::now());
            }
        },
    )
}

fn polish_file(path: Option<&str>) -> Result<()> {
    use anyhow::Context;
    let path = path.context("usage: --polish-file <transcript.txt>")?;
    let transcript = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let models_dir = diktafon_protocol::models_dir();
    let model_path =
        diktafond::manifest::model_path(&models_dir, diktafond::manifest::DEFAULT_POLISHING_MODEL)?;
    let prompt = diktafond::manifest::model(diktafond::manifest::DEFAULT_POLISHING_MODEL)?.prompt;
    let polisher = diktafond::llm::Polisher::load(&model_path, prompt)?;
    let control_line = diktafon_protocol::SessionConfig::default().control_line;
    let start = std::time::Instant::now();
    let polished = polisher.polish(transcript.trim(), &control_line)?;
    let (words_in, words_out) = (
        transcript.split_whitespace().count(),
        polished.split_whitespace().count(),
    );
    println!(
        "in {words_in} words, out {words_out} words ({:.0}%), {:.2?}",
        100.0 * words_out as f32 / words_in.max(1) as f32,
        start.elapsed()
    );
    println!(
        "--- tail: {}",
        polished
            .split_whitespace()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" ")
    );
    Ok(())
}
