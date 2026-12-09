//! What the agents cost today, all sessions together, as they tell it
//! themselves (the cumulative `cost` of their `usage` updates), kept in
//! `<state dir>/spend.json`. A day is a UTC day. With `daily` set in the
//! `[budget]` table of dev's config file, the session whose turn takes the
//! day past it is told so, once that day.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::state::now;
use crate::store;

const FILE: &str = "spend.json";

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    budget: Budget,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Budget {
    /// In the currency the agents report, `0` for none.
    #[serde(default)]
    daily: f64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Day {
    /// Days since the unix epoch.
    day: u64,
    amount: f64,
    currency: String,
    /// The budget was passed, and a session told.
    #[serde(default)]
    warned: bool,
}

pub struct Spend {
    path: PathBuf,
    daily: f64,
    day: Mutex<Day>,
}

fn today() -> u64 {
    now() / 86400
}

/// `12.5` US dollars as `$12.50`, else `12.50 EUR`.
fn money(amount: f64, currency: &str) -> String {
    if currency == "USD" {
        format!("${amount:.2}")
    } else {
        format!("{amount:.2} {currency}")
    }
}

impl Spend {
    /// The day's spend stored in the state directory `state`, with the budget
    /// of the config file at `config`.
    pub fn load(state: &Path, config: Option<&Path>) -> Self {
        let path = state.join(FILE);
        let day = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let daily = config
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| toml_edit::de::from_str::<ConfigFile>(&text).ok())
            .map_or(0.0, |parsed| parsed.budget.daily);
        Self {
            path,
            daily,
            day: Mutex::new(day),
        }
    }

    /// Counts `amount` more spent; returns what to tell the session that
    /// spent it when that takes the day past the budget.
    pub fn add(&self, amount: f64, currency: &str) -> Option<String> {
        let mut day = self.day.lock().unwrap_or_else(|e| e.into_inner());
        if day.day != today() {
            *day = Day {
                day: today(),
                ..Day::default()
            };
        }
        day.amount += amount;
        currency.clone_into(&mut day.currency);
        let passed = self.daily > 0.0 && day.amount >= self.daily && !day.warned;
        day.warned |= passed;
        if let Ok(bytes) = serde_json::to_vec(&*day)
            && let Err(error) = store::write_private(&self.path, &bytes)
        {
            tracing::warn!("cannot store the day's spend: {error}");
        }
        passed.then(|| {
            format!(
                "today's spend passed the daily budget of {}: {} across all sessions",
                money(self.daily, currency),
                money(day.amount, currency)
            )
        })
    }

    /// `{amount, currency, budget?}` of the day, `None` with nothing spent.
    pub fn today(&self) -> Option<Value> {
        let day = self.day.lock().unwrap_or_else(|e| e.into_inner());
        if day.day != today() || day.currency.is_empty() {
            return None;
        }
        let mut spent = json!({ "amount": day.amount, "currency": day.currency });
        if self.daily > 0.0 {
            spent["budget"] = self.daily.into();
        }
        Some(spent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_day_passes_its_budget_once() {
        let dir = std::env::temp_dir().join(format!("dev-spend-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "[budget]\ndaily = 10\n").unwrap();
        let spend = Spend::load(&dir, Some(&config));
        assert_eq!(spend.today(), None);
        assert_eq!(spend.add(6.0, "USD"), None);
        assert_eq!(
            spend.add(4.5, "USD").as_deref(),
            Some("today's spend passed the daily budget of $10.00: $10.50 across all sessions")
        );
        assert_eq!(spend.add(1.0, "USD"), None);
        let reloaded = Spend::load(&dir, Some(&config));
        assert_eq!(
            reloaded.today(),
            Some(json!({ "amount": 11.5, "currency": "USD", "budget": 10.0 }))
        );
        assert_eq!(reloaded.add(1.0, "USD"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
