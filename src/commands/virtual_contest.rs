use crate::atcoder;
use crate::browser;
use crate::workspace;
use crate::workspace::CurrentContext;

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

    // Determine start time
    let target = match &at {
        Some(time_str) => super::new::resolve_target_time(time_str)?,
        None => auto_calculate_start_time(),
    };

    // Format as YYYY-MM-DD HH:MM:SS for pasting into AtCoder form
    let formatted_time = target.strftime("%Y-%m-%d %H:%M:%S").to_string();

    // Copy to clipboard
    let copied = arboard::Clipboard::new()
        .and_then(|mut cb| cb.set_text(&formatted_time))
        .is_ok();

    // Open virtual registration page in browser
    let virtual_url = format!("{}/contests/{}/virtual", atcoder::BASE_URL, contest_id);
    browser::open(&virtual_url);

    if copied {
        println!("Start time copied to clipboard: {}", formatted_time);
    } else {
        println!("Start time: {} (clipboard copy failed)", formatted_time);
    }
    println!("Opened virtual registration page. Paste the time and click register.");

    // Wait until start time
    super::new::wait_until(target).await?;

    // Create workspace (same as `acr new --at`)
    super::new::setup_contest_workspace(&contest_id, &problems, true).await
}

/// Auto-calculate start time: next full minute + 1 minute buffer.
/// E.g., if now is 07:56:25, returns 07:58:00.
fn auto_calculate_start_time() -> jiff::ZonedDateTime {
    start_time_from(&jiff::ZonedDateTime::now())
}

fn start_time_from(now: &jiff::ZonedDateTime) -> jiff::ZonedDateTime {
    let minute = jiff::SignedDuration::from_mins(1);
    let rounded = now
        .checked_add(minute)
        .unwrap()
        .with()
        .second(0)
        .subsec_nanosecond(0)
        .build()
        .unwrap();
    rounded.checked_add(minute).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(now: &str) -> String {
        let now: jiff::Timestamp = now.parse().unwrap();
        let offset = jiff::tz::Offset::from_hours(9).unwrap();
        let now = now.to_zoned_datetime(jiff::tz::TimeZone::fixed(offset));
        start_time_from(&now)
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string()
    }

    #[test]
    fn start_time_is_next_full_minute_plus_one() {
        assert_eq!(start("2026-12-12T07:56:25.5+09:00"), "2026-12-12 07:58:00");
        assert_eq!(start("2026-12-12T07:56:00+09:00"), "2026-12-12 07:58:00");
        assert_eq!(
            start("2026-12-12T07:56:59.999+09:00"),
            "2026-12-12 07:58:00"
        );
    }

    #[test]
    fn start_time_rolls_over_midnight() {
        assert_eq!(start("2026-12-31T23:58:30+09:00"), "2027-01-01 00:00:00");
    }
}
