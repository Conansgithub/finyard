//! 每一轮末尾给模型看的那一行，和算钱要的价目。
//!
//! 价目、窗口是 2026-12-23 从两家的公开文档抄的，只是个估算；价钱变了、用的是别的模型，在 `config.json` 里写。
use std::time::Duration;

/// 每 100 万 token 多少美元。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub input: f64,
    pub cached: f64,
    pub write: f64,
    pub output: f64,
    /// 输入超过这么多 token 的请求，整个按另一档算：（多少，输入那几样乘几，输出乘几）
    pub long: Option<(u64, f64, f64)>,
}

const fn price(input: f64, cached: f64, write: f64, output: f64, long: Option<(u64, f64, f64)>) -> Price {
    Price {
        input,
        cached,
        write,
        output,
        long,
    }
}

const GPT_LONG: Option<(u64, f64, f64)> = Some((272_000, 2.0, 1.5));
const HAIKU_LONG: Option<(u64, f64, f64)> = Some((100_000, 5.0, 5.0));

/// （模型名，价目，上下文窗口）。名字要一样，或者后面只多一个日期。
const KNOWN: &[(&str, Price, u64)] = &[
    ("gpt-6.3-astra", price(8.0, 0.4, 10.0, 40.0, GPT_LONG), 1_050_000),
    ("gpt-6.2-astra", price(8.0, 0.4, 10.0, 40.0, GPT_LONG), 1_050_000),
    ("gpt-6.2-sol", price(2.0, 0.1, 2.5, 10.0, GPT_LONG), 1_050_000),
    ("gpt-6.1-sol", price(2.0, 0.1, 2.5, 10.0, GPT_LONG), 1_050_000),
    ("gpt-6.1-terra", price(1.0, 0.05, 1.25, 5.0, GPT_LONG), 1_050_000),
    ("gpt-6-luna", price(0.1, 0.01, 0.125, 0.5, GPT_LONG), 1_050_000),
    ("claude-fable-5-2", price(8.0, 0.2, 10.0, 40.0, None), 1_000_000),
    ("claude-opus-5-6", price(4.0, 0.2, 5.0, 20.0, None), 1_000_000),
    ("claude-opus-5-5", price(4.0, 0.2, 5.0, 20.0, None), 1_000_000),
    ("claude-sonnet-5-6", price(2.0, 0.1, 2.5, 10.0, None), 1_000_000),
    ("claude-haiku-5-5", price(0.1, 0.01, 0.125, 0.5, HAIKU_LONG), 1_000_000),
    ("claude-haiku-4-5", price(1.0, 0.1, 1.25, 5.0, None), 200_000),
];

fn known(model: &str) -> Option<&'static (&'static str, Price, u64)> {
    KNOWN.iter().find(|(n, ..)| {
        model
            .strip_prefix(n)
            .is_some_and(|r| r.is_empty() || r.starts_with('-') && r.len() > 8 && r[1..].bytes().all(|b| b.is_ascii_digit() || b == b'-'))
    })
}

pub fn price_of(model: &str) -> Option<Price> {
    known(model).map(|k| k.1)
}

pub fn window_of(model: &str) -> Option<u64> {
    known(model).map(|k| k.2)
}

/// 一次请求用了多少。`input` 是全部输入，读缓存的、写缓存的都算在里面。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub cached: u64,
    pub written: u64,
    pub output: u64,
    /// 对方自己报的价钱
    pub cost: Option<f64>,
}

impl Usage {
    pub fn cost_at(&self, p: Option<Price>) -> Option<f64> {
        if self.cost.is_some() {
            return self.cost;
        }
        let p = p?;
        let (i, o) = match p.long {
            Some((over, i, o)) if self.input > over => (i, o),
            _ => (1.0, 1.0),
        };
        let fresh = self.input.saturating_sub(self.cached + self.written) as f64;
        let side = fresh * p.input + self.cached as f64 * p.cached + self.written as f64 * p.write;
        Some((side * i + self.output as f64 * p.output * o) / 1e6)
    }

    pub fn add(&mut self, u: &Usage) {
        self.input += u.input;
        self.cached += u.cached;
        self.written += u.written;
        self.output += u.output;
    }
}

/// 仪表那一行要的全部。token、价钱是这个会话累计的。
pub struct Meter {
    pub round: u64,
    pub context: u64,
    pub window: Option<u64>,
    pub total: Usage,
    /// 不知道价钱就没有
    pub cost: Option<f64>,
    pub round_time: Duration,
    pub total_time: Duration,
}

pub const MARK: &str = "[meter]";

impl Meter {
    /// 给模型看的，用英文：短，每个模型都认得。
    pub fn line(&self) -> String {
        let window = self.window.map_or(String::new(), |w| format!(" / {}", commas(w)));
        let cost = self.cost.map_or(String::new(), |c| {
            format!(" | ${}", if c < 1.0 { format!("{c:.4}") } else { format!("{c:.2}") })
        });
        format!(
            "{MARK} round {} | context {}{window} tokens | in {} (cached {}) out {}{cost} | {} this round, {} total",
            self.round,
            commas(self.context),
            commas(self.total.input),
            commas(self.total.cached),
            commas(self.total.output),
            took(self.round_time),
            took(self.total_time)
        )
    }
}

fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn took(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 60.0 {
        format!("{s:.1}s")
    } else if s < 3600.0 {
        format!("{:.1}min", s / 60.0)
    } else {
        format!("{:.1}h", s / 3600.0)
    }
}

/// 给人看的数：`48.2K`。
pub fn short(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}K", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_has_everything_on_one_line() {
        let mut m = Meter {
            round: 3,
            context: 12_345,
            window: Some(400_000),
            total: Usage {
                input: 45_678,
                cached: 40_000,
                written: 0,
                output: 1_234,
                cost: None,
            },
            cost: Some(0.1234),
            round_time: Duration::from_millis(8_400),
            total_time: Duration::from_secs(126),
        };
        assert_eq!(
            m.line(),
            "[meter] round 3 | context 12,345 / 400,000 tokens | in 45,678 (cached 40,000) out 1,234 | $0.1234 | 8.4s this round, 2.1min total"
        );
        m.cost = None;
        m.window = None;
        assert_eq!(
            m.line(),
            "[meter] round 3 | context 12,345 tokens | in 45,678 (cached 40,000) out 1,234 | 8.4s this round, 2.1min total"
        );
    }

    #[test]
    fn prices() {
        let u = Usage {
            input: 100_000,
            cached: 80_000,
            written: 10_000,
            output: 1000,
            cost: None,
        };
        let c = u.cost_at(price_of("claude-opus-5-6")).unwrap();
        assert!((c - (0.04 + 0.016 + 0.05 + 0.02)).abs() < 1e-9, "{c}");
        let long = Usage {
            input: 300_000,
            output: 1000,
            ..Usage::default()
        };
        let c = long.cost_at(price_of("gpt-6.2-sol")).unwrap();
        assert!((c - (1.2 + 0.015)).abs() < 1e-9, "{c}");
        assert_eq!(Usage { cost: Some(0.5), ..u }.cost_at(None), Some(0.5));
        assert_eq!(u.cost_at(price_of("llama-4")), None);
        assert!(price_of("claude-haiku-4-5-20251001").is_some());
        // 名字只是开头一样的不是同一个模型
        assert!(price_of("gpt-6.2-sol-mini").is_none() && window_of("claude-opus-5-65").is_none());
    }
}
