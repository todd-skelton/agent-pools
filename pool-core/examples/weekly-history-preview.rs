//! Read-only before/after forecast for a staged weekly-plan-history file. Prints no account IDs.
use pool_core::{forecast, js};
use serde_json::Value;
use std::{
    env, fs,
    io::{self, BufRead},
    path::PathBuf,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.len() != 2 {
        return Err("usage: weekly-history-preview INSTALL_ROOT HISTORY_FILE".into());
    }
    let root = PathBuf::from(&args[0]);
    let read = |path: PathBuf| -> Result<Value, Box<dyn std::error::Error>> {
        Ok(serde_json::from_str(
            fs::read_to_string(path)?.trim_start_matches('\u{feff}'),
        )?)
    };
    let pool = read(root.join("state/pool-state.json"))?;
    let settings = read(root.join("state/install.json"))?;
    let history = read(PathBuf::from(&args[1]))?;
    let now = js::date_parse_value(pool.get("checkedAt"));
    let accounts = pool["accounts"].as_array().ok_or("missing accounts")?;
    let (config, _) = forecast::forecast_config(settings.get("capacityForecast"));
    let since = now - (config.lookback_hours + 48.) * forecast::HOUR;
    let mut samples = Vec::new();
    for name in ["logs/usage-samples.jsonl.1", "logs/usage-samples.jsonl"] {
        let file = match fs::File::open(root.join(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        for line in io::BufReader::new(file).lines() {
            if let Ok(v) = serde_json::from_str::<Value>(&line?) {
                let t = js::date_parse_value(v.get("at"));
                if (since..=now).contains(&t) {
                    samples.push((t, v));
                }
            }
        }
    }
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut samples: Vec<_> = samples.into_iter().map(|(_, s)| s).collect();
    for label in ["before", "after"] {
        if label == "after" {
            println!(
                "Recovered {} weekly readings",
                forecast::history::recover(&mut samples, &history)
            );
        }
        let doc = forecast::build_forecast(accounts, &samples, &config, now, None, &[], false);
        for (p, f) in doc["providers"].as_object().ok_or("missing providers")? {
            println!("{label} {p}: observedHours={} demandUnitsPerHour={} demandToSupply={} weightedSupply={}",
                f["demand"]["observedHours"], f["demand"]["unitsPerHour"],
                f["projection"]["demandToNaturalSupply"], f["supply"]["weightedAccounts"]);
        }
    }
    Ok(())
}
