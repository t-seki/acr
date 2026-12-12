use anyhow::Context;

use crate::atcoder::AtCoderClient;
use crate::commands::workspace_launcher;
use crate::config;
use crate::error;
use crate::workspace;
use crate::workspace::CurrentContext;

pub(crate) async fn retry_with_backoff<T, F, Fut>(max_secs: u64, mut f: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let start = std::time::Instant::now();
    let mut attempt = 0u32;
    loop {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) if max_secs == 0 || start.elapsed().as_secs() >= max_secs => {
                return Err(e);
            }
            Err(_) => {
                let delay = std::cmp::min(2u64.pow(attempt), 15);
                attempt += 1;
                eprintln!(
                    "  Retrying in {}s... ({}s / {}s)",
                    delay,
                    start.elapsed().as_secs(),
                    max_secs,
                );
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
            }
        }
    }
}

/// Parse HH:MM (or HH:MM:SS) and resolve to the nearest date occurrence.
/// Returns the resolved local datetime.
pub fn resolve_target_time(time_str: &str) -> anyhow::Result<jiff::ZonedDateTime> {
    resolve_target_time_from(time_str, &jiff::ZonedDateTime::now())
}

fn resolve_target_time_from(
    time_str: &str,
    now: &jiff::ZonedDateTime,
) -> anyhow::Result<jiff::ZonedDateTime> {
    let target_time = parse_target_time(time_str)?;
    let target = nearest_occurrence(now.datetime(), target_time)?;
    // Like chrono's `single()`: a time skipped or repeated by a DST change is an
    // error rather than being silently resolved to one side.
    now.time_zone()
        .to_ambiguous_zoned_datetime(target)
        .unambiguous()
        // Drop jiff's error so that, as with chrono, no cause is chained under it.
        .ok()
        .context("Failed to resolve target time")
}

/// Parse HH:MM or HH:MM:SS.
fn parse_target_time(time_str: &str) -> anyhow::Result<jiff::civil::Time> {
    jiff::civil::Time::strptime("%H:%M", time_str)
        .or_else(|_| jiff::civil::Time::strptime("%H:%M:%S", time_str))
        .map_err(|_| {
            anyhow::anyhow!(
                "Invalid time format: '{}'. Use HH:MM (e.g. 21:00)",
                time_str
            )
        })
}

/// Pick whichever of yesterday, today and tomorrow at `time` is nearest to `now`.
/// On a tie the earlier candidate wins.
fn nearest_occurrence(
    now: jiff::civil::DateTime,
    time: jiff::civil::Time,
) -> anyhow::Result<jiff::civil::DateTime> {
    let day = jiff::SignedDuration::from_hours(24);
    let today = now.date().to_datetime(time);
    let tomorrow = today.checked_add(day)?;
    let yesterday = today.checked_sub(day)?;
    let candidates = [yesterday, today, tomorrow];
    Ok(*candidates
        .iter()
        .min_by_key(|c| c.duration_since(now).abs())
        .unwrap())
}

/// The line printed once before the countdown starts.
fn waiting_message(target: jiff::civil::DateTime, wait: jiff::SignedDuration) -> String {
    format!(
        "Waiting until {} ({:.0}s remaining)... Press Ctrl+C to cancel.",
        target.strftime("%H:%M"),
        wait.as_secs(),
    )
}

/// The countdown line, or `None` once the target has been reached.
fn countdown_line(remaining: jiff::SignedDuration) -> Option<String> {
    if remaining <= jiff::SignedDuration::ZERO {
        return None;
    }
    let secs = remaining.as_secs();
    let mins = secs / 60;
    let secs = secs % 60;
    Some(format!("\r\x1b[K  {}m {:02}s remaining...", mins, secs))
}

/// Wait until the specified time, showing a countdown.
pub async fn wait_until(target: jiff::ZonedDateTime) -> anyhow::Result<()> {
    let now = jiff::ZonedDateTime::now();
    if target > now {
        println!(
            "{}",
            waiting_message(target.datetime(), target.duration_since(&now))
        );
        while let Some(line) = countdown_line(target.duration_since(&jiff::ZonedDateTime::now())) {
            eprint!("{}", line);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        eprintln!("\r\x1b[K  Time reached! Starting...");
    }
    Ok(())
}

/// Create contest workspace, fetch test cases, and open browser/editor.
/// Shared by `new` and `virtual` commands.
pub async fn setup_contest_workspace(
    contest_id: &str,
    problems: &[String],
    is_at_mode: bool,
) -> anyhow::Result<()> {
    let session = config::session::load()?;
    let client = AtCoderClient::with_session(&session.revel_session)?;

    // Check if directory already exists
    let cwd = std::env::current_dir()?;
    if cwd.join(contest_id).exists() {
        return Err(error::AcrError::ContestAlreadyExists(contest_id.to_string()).into());
    }

    // Fetch contest info
    if is_at_mode {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    println!("Fetching contest info...");
    let retry_secs = if is_at_mode { 60 } else { 0 };
    let contest = retry_with_backoff(retry_secs, || client.fetch_contest(contest_id)).await?;

    // Filter target problems
    let filter: Vec<String> = problems.iter().map(|p| p.to_uppercase()).collect();
    let target_problems: Vec<crate::atcoder::Problem> = contest
        .problems
        .into_iter()
        .filter(|p| filter.is_empty() || filter.contains(&p.alphabet.to_uppercase()))
        .collect();

    if target_problems.is_empty() {
        anyhow::bail!("No matching problems found.");
    }

    // Load template and create workspace
    let template = config::global::load_template()?;
    let workspace_dir = workspace::generator::create_contest_workspace(
        &cwd,
        contest_id,
        &target_problems,
        &template,
    )?;

    // Fetch sample cases in parallel
    let pb = indicatif::ProgressBar::new(target_problems.len() as u64);
    pb.set_style(
        indicatif::ProgressStyle::default_bar()
            .template("{msg} [{bar:30}] {pos}/{len}")
            .expect("valid template"),
    );
    pb.set_message("Fetching samples");

    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
    let mut handles = Vec::new();
    for problem in &target_problems {
        let client = AtCoderClient::with_session(&session.revel_session)?;
        let contest_id = contest_id.to_string();
        let task_screen_name = problem.task_screen_name.clone();
        let problem_dir = workspace_dir.join(problem.alphabet.to_lowercase());
        let pb = pb.clone();
        let semaphore = semaphore.clone();
        let alphabet = problem.alphabet.clone();
        handles.push(tokio::spawn(async move {
            let _permit = semaphore.acquire().await?;
            let cases = retry_with_backoff(retry_secs, || {
                client.fetch_sample_cases(&contest_id, &task_screen_name)
            })
            .await?;
            let count = cases.len();
            workspace::testcase::save(&problem_dir, &cases)?;
            pb.inc(1);
            Ok::<(String, usize), anyhow::Error>((alphabet, count))
        }));
    }
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await??);
    }
    pb.finish_and_clear();

    let mut warnings: Vec<String> = results
        .iter()
        .filter(|(_, count)| *count == 0)
        .map(|(alphabet, _)| alphabet.clone())
        .collect();

    // --at mode: retry if all problems have 0 test cases
    if is_at_mode && warnings.len() == target_problems.len() && !target_problems.is_empty() {
        let max_retry_secs = 60;
        let retry_interval = 5;
        let start = std::time::Instant::now();
        eprintln!(
            "No test cases found yet. Retrying for up to {}s...",
            max_retry_secs
        );
        while start.elapsed().as_secs() < max_retry_secs {
            tokio::time::sleep(std::time::Duration::from_secs(retry_interval)).await;
            let mut any_found = false;
            for problem in &target_problems {
                let client = AtCoderClient::with_session(&session.revel_session)?;
                let cases = client
                    .fetch_sample_cases(contest_id, &problem.task_screen_name)
                    .await;
                if let Ok(cases) = cases
                    && !cases.is_empty()
                {
                    workspace::testcase::save(
                        &workspace_dir.join(problem.alphabet.to_lowercase()),
                        &cases,
                    )?;
                    any_found = true;
                }
            }
            if any_found {
                // Fetch remaining problems
                for problem in &target_problems {
                    let problem_dir = workspace_dir.join(problem.alphabet.to_lowercase());
                    let existing = workspace::testcase::load(&problem_dir)?;
                    if existing.is_empty() {
                        let client = AtCoderClient::with_session(&session.revel_session)?;
                        if let Ok(cases) = client
                            .fetch_sample_cases(contest_id, &problem.task_screen_name)
                            .await
                        {
                            workspace::testcase::save(&problem_dir, &cases)?;
                        }
                    }
                }
                warnings.clear();
                // Re-check for warnings
                for problem in &target_problems {
                    let problem_dir = workspace_dir.join(problem.alphabet.to_lowercase());
                    let cases = workspace::testcase::load(&problem_dir)?;
                    if cases.is_empty() {
                        warnings.push(problem.alphabet.clone());
                    }
                }
                eprintln!("Test cases fetched.");
                break;
            }
            let elapsed = start.elapsed().as_secs();
            eprint!("\r\x1b[K  Retrying... ({}s / {}s)", elapsed, max_retry_secs);
        }
    }

    for (alphabet, count) in &results {
        if *count == 0 {
            eprintln!(
                "Warning: No test cases found for problem {}. Use `acr update -t {}` to retry.",
                alphabet.to_uppercase(),
                alphabet.to_lowercase(),
            );
        } else {
            println!(
                "Fetched {} test case(s) for problem {}.",
                count,
                alphabet.to_uppercase()
            );
        }
    }

    let first = target_problems.first();
    let problem_url = first.map(|p| p.url.as_str());
    let problem_main_rs = first.map(|p| {
        workspace_dir
            .join(p.alphabet.to_lowercase())
            .join("src/main.rs")
    });
    workspace_launcher::launch_workspace(&workspace_dir, problem_url, problem_main_rs.as_deref());

    println!("Created workspace: {}", workspace_dir.display());
    Ok(())
}

pub async fn execute(
    contest_id: String,
    problems: Vec<String>,
    at: Option<String>,
) -> anyhow::Result<()> {
    let current = workspace::detect_current_context();
    match current {
        CurrentContext::ProblemDir(_) | CurrentContext::ContestDir(_) => {
            anyhow::bail!("Cannot create a new contest inside a problem or contest directory.");
        }
        CurrentContext::Outside => {}
    }

    workspace::ensure_acr_initialized(&std::env::current_dir()?)?;

    // --at: wait until the specified time
    if let Some(ref time_str) = at {
        let target = resolve_target_time(time_str)?;
        wait_until(target).await?;
    }

    setup_contest_workspace(&contest_id, &problems, at.is_some()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // Helpers that build the time-crate values; the assertions below only
    // compare strings, so they stay the same across a change of time crate.
    fn civil(s: &str) -> jiff::civil::DateTime {
        jiff::civil::DateTime::strptime("%Y-%m-%d %H:%M:%S", s).unwrap()
    }

    fn fmt_civil(dt: jiff::civil::DateTime) -> String {
        dt.strftime("%Y-%m-%d %H:%M:%S").to_string()
    }

    fn fmt_time(t: jiff::civil::Time) -> String {
        t.strftime("%H:%M:%S").to_string()
    }

    fn secs(n: i64) -> jiff::SignedDuration {
        jiff::SignedDuration::from_secs(n)
    }

    fn millis(n: i64) -> jiff::SignedDuration {
        jiff::SignedDuration::from_millis(n)
    }

    fn nearest(now: &str, time: &str) -> String {
        fmt_civil(nearest_occurrence(civil(now), parse_target_time(time).unwrap()).unwrap())
    }

    #[test]
    fn parse_accepts_hh_mm_and_hh_mm_ss() {
        assert_eq!(fmt_time(parse_target_time("21:00").unwrap()), "21:00:00");
        assert_eq!(fmt_time(parse_target_time("21:00:30").unwrap()), "21:00:30");
        assert_eq!(fmt_time(parse_target_time("00:00").unwrap()), "00:00:00");
        assert_eq!(fmt_time(parse_target_time("23:59:59").unwrap()), "23:59:59");
    }

    #[test]
    fn parse_accepts_single_digit_fields() {
        assert_eq!(fmt_time(parse_target_time("9:00").unwrap()), "09:00:00");
        assert_eq!(fmt_time(parse_target_time("09:5").unwrap()), "09:05:00");
        assert_eq!(fmt_time(parse_target_time("9:5:7").unwrap()), "09:05:07");
    }

    #[test]
    fn parse_rejects_invalid_input_with_message() {
        for input in [
            "",
            "21",
            "abc",
            "24:00",
            "21:60",
            "21:00:61",
            "21:00:00:00",
            "21:00 ",
            "21-00",
            "+21:00",
            "021:00",
        ] {
            let err = parse_target_time(input).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Invalid time format: '{}'. Use HH:MM (e.g. 21:00)", input),
                "input: {:?}",
                input
            );
        }
    }

    #[test]
    fn parse_accepts_leading_whitespace() {
        assert_eq!(fmt_time(parse_target_time(" 21:00").unwrap()), "21:00:00");
    }

    #[test]
    fn parse_accepts_leap_second() {
        // chrono kept this as a leap second (23:59:60); jiff clamps it to
        // 23:59:59. Accepted on purpose when moving to jiff (#189).
        assert_eq!(fmt_time(parse_target_time("23:59:60").unwrap()), "23:59:59");
    }

    #[test]
    fn nearest_picks_today_when_closest() {
        assert_eq!(
            nearest("2026-12-12 20:00:00", "21:00"),
            "2026-12-12 21:00:00"
        );
        assert_eq!(
            nearest("2026-12-12 21:30:00", "21:00"),
            "2026-12-12 21:00:00"
        );
    }

    #[test]
    fn nearest_picks_tomorrow_across_midnight() {
        assert_eq!(
            nearest("2026-12-12 23:50:00", "00:10"),
            "2026-12-13 00:10:00"
        );
        assert_eq!(
            nearest("2026-12-31 23:59:00", "00:00"),
            "2027-01-01 00:00:00"
        );
    }

    #[test]
    fn nearest_picks_yesterday_across_midnight() {
        assert_eq!(
            nearest("2026-12-13 00:10:00", "23:50"),
            "2026-12-12 23:50:00"
        );
    }

    #[test]
    fn nearest_tie_prefers_earlier_candidate() {
        // 12 hours either side: yesterday 21:00 vs today 21:00 from 09:00.
        assert_eq!(
            nearest("2026-12-12 09:00:00", "21:00"),
            "2026-12-11 21:00:00"
        );
        // today 09:00 vs tomorrow 09:00 from 21:00.
        assert_eq!(
            nearest("2026-12-12 21:00:00", "09:00"),
            "2026-12-12 09:00:00"
        );
    }

    #[test]
    fn waiting_message_shows_hh_mm_and_seconds() {
        assert_eq!(
            waiting_message(civil("2026-12-12 21:00:30"), secs(3630)),
            "Waiting until 21:00 (3630s remaining)... Press Ctrl+C to cancel."
        );
        assert_eq!(
            waiting_message(civil("2026-12-12 09:05:00"), millis(1999)),
            "Waiting until 09:05 (1s remaining)... Press Ctrl+C to cancel."
        );
    }

    #[test]
    fn countdown_line_shows_minutes_and_padded_seconds() {
        assert_eq!(
            countdown_line(secs(125)).as_deref(),
            Some("\r\x1b[K  2m 05s remaining...")
        );
        assert_eq!(
            countdown_line(secs(3600)).as_deref(),
            Some("\r\x1b[K  60m 00s remaining...")
        );
        assert_eq!(
            countdown_line(millis(999)).as_deref(),
            Some("\r\x1b[K  0m 00s remaining...")
        );
    }

    #[test]
    fn countdown_line_ends_at_target() {
        assert_eq!(countdown_line(secs(0)), None);
        assert_eq!(countdown_line(secs(-1)), None);
    }

    fn resolve_in_new_york(now: &str, time: &str) -> Result<String, String> {
        let tz = jiff::tz::TimeZone::get("America/New_York").unwrap();
        let now = civil(now).to_zoned_datetime(tz).unwrap();
        resolve_target_time_from(time, &now)
            .map(|z| z.strftime("%Y-%m-%d %H:%M:%S %:z").to_string())
            // `{:#}` includes the whole cause chain, as `main` would print it.
            .map_err(|e| format!("{:#}", e))
    }

    #[test]
    fn resolve_returns_target_in_the_time_zone_of_now() {
        assert_eq!(
            resolve_in_new_york("2026-07-01 20:00:00", "21:00"),
            Ok("2026-07-01 21:00:00 -04:00".to_string())
        );
    }

    #[test]
    fn resolve_rejects_time_skipped_by_dst() {
        assert_eq!(
            resolve_in_new_york("2026-03-08 01:00:00", "02:30"),
            Err("Failed to resolve target time".to_string())
        );
    }

    #[test]
    fn resolve_rejects_time_repeated_by_dst() {
        assert_eq!(
            resolve_in_new_york("2026-11-01 00:30:00", "01:30"),
            Err("Failed to resolve target time".to_string())
        );
    }

    #[test]
    fn resolve_reports_invalid_format() {
        assert_eq!(
            resolve_in_new_york("2026-07-01 20:00:00", "25:00"),
            Err("Invalid time format: '25:00'. Use HH:MM (e.g. 21:00)".to_string())
        );
    }
}
