//! 代理通道的会话令牌：核心签发、核心校验，代理是谁只看令牌，不看它自己报的任何字段。
//!
//! 「一次性」的意思：一个令牌只属于一个 `(提供方, 这一代, 会话)`，只在内存里，提供方这一代结束就作废，
//! 不存盘、不跨代、不能换绑到别的会话。同一个会话再要，给回同一个；会话换了一代，必须重新签发。
//!
//! 刚签出来的还不算数（待定）：使用方在 `send` 里写的会话号可能是编的，要等提供方回了 `ok` 才作准（[`Tokens::confirm`]）。
//! 提供方回错、没转到、没等到回包的，当场作废（[`Tokens::discard`]）；两样都没等到的，过 [`PENDING_TTL`] 清掉。
//! 所以占着名额的只有提供方认过的会话，和正在路上的那几个调用。

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// 令牌的前缀（带版本）。
pub const PREFIX: &str = "fyc1";
/// 同时有效的令牌最多多少个。到了就不再签发（`start` 照常转，只是不带 `coord_env`）。
pub const LIVE_MAX: usize = 1024;
/// 签发以后多久提供方还没认就作废（比等提供方回包的 60 秒长）。
pub const PENDING_TTL: Duration = Duration::from_secs(120);

/// 令牌背后的那个代理会话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub provider: String,
    pub generation: u64,
    pub conv: String,
}

struct Live {
    secret: String,
    provider: String,
    generation: u64,
    /// `start` 转出去时会话号还没有：等提供方回了再绑
    conv: Option<String>,
    /// 提供方回过 `ok`，这个会话真的有。没认的不算数，也不长留
    confirmed: bool,
    /// 签发、或者待定时又给出去一次的时刻
    issued: Instant,
}

/// 签出来的一个令牌。
pub struct Issued {
    /// 令牌中间那一段，不是秘密
    pub id: String,
    pub token: String,
    /// 提供方还没认这个会话：调用方要记着这次转发，按回包 [`Tokens::confirm`] 或 [`Tokens::discard`]
    pub pending: bool,
}

#[derive(Default)]
pub struct Tokens {
    /// 键是令牌中间那一段（号），不是秘密
    live: BTreeMap<String, Live>,
}

fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    // SAFETY: 缓冲有效，长度如实给出。
    unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) };
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 比两段字，用时不随「前面有几个字一样」变。
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Live {
    fn is(&self, provider: &str, generation: u64, conv: &str) -> bool {
        self.provider == provider && self.generation == generation && self.conv.as_deref() == Some(conv)
    }
}

impl Tokens {
    pub fn len(&self) -> usize {
        self.live.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    fn token(id: &str, l: &Live) -> String {
        format!("{PREFIX}.{id}.{}", l.secret)
    }

    /// 签发。带了 `conv` 并且这个 `(提供方, 代, 会话)` 已经有令牌：给回同一个（待定的也是，几个 `send` 可以同时在路上）。
    /// 到了 [`LIVE_MAX`] 返回 `None`。
    pub fn issue(&mut self, provider: &str, generation: u64, conv: Option<&str>, now: Instant) -> Option<Issued> {
        self.live.retain(|_, l| l.confirmed || now.duration_since(l.issued) < PENDING_TTL);
        // 认过的、待定的都有时给认过的：代理手里拿着的是它
        if let Some(c) = conv
            && let Some((id, l)) = self
                .live
                .iter_mut()
                .filter(|(_, l)| l.is(provider, generation, c))
                .min_by_key(|(_, l)| !l.confirmed)
        {
            l.issued = now;
            return Some(Issued {
                id: id.clone(),
                token: Self::token(id, l),
                pending: !l.confirmed,
            });
        }
        if self.live.len() >= LIVE_MAX {
            return None;
        }
        let id = random_hex(8);
        let l = Live {
            secret: random_hex(24),
            provider: provider.into(),
            generation,
            conv: conv.map(str::to_string),
            confirmed: false,
            issued: now,
        };
        let token = Self::token(&id, &l);
        self.live.insert(id.clone(), l);
        Some(Issued { id, token, pending: true })
    }

    /// 提供方回了 `ok`：会话真的有，令牌从现在起算数。返回这个令牌还在不在。
    ///
    /// `start` 签的时候没有会话号，用回包里的 `conv` 绑上，只绑这一次；回包里没有，或者那个会话已经有认过的令牌：作废。
    /// `send` 签的时候就有会话号，不看 `conv`。
    pub fn confirm(&mut self, id: &str, conv: Option<&str>) -> bool {
        let Some(l) = self.live.get(id) else { return false };
        if l.confirmed {
            return true;
        }
        let bound = match (&l.conv, conv) {
            (Some(c), _) => Some(c.clone()),
            (None, Some(c)) if !self.live.values().any(|o| o.confirmed && o.is(&l.provider, l.generation, c)) => Some(c.to_string()),
            (None, _) => None,
        };
        let Some(c) = bound else {
            self.live.remove(id);
            return false;
        };
        let l = self.live.get_mut(id).expect("刚查过");
        (l.conv, l.confirmed) = (Some(c), true);
        true
    }

    /// 提供方没认（回了错、没转到、没等到回包）：待定的作废。认过的不动：一次 `send` 没成不等于会话没了。
    pub fn discard(&mut self, id: &str) -> bool {
        self.live.get(id).is_some_and(|l| !l.confirmed) && self.live.remove(id).is_some()
    }

    /// 这个号的令牌还在不在。
    pub fn has(&self, id: &str) -> bool {
        self.live.contains_key(id)
    }

    /// 这个号的令牌提供方认过了。
    pub fn confirmed(&self, id: &str) -> bool {
        self.live.get(id).is_some_and(|l| l.confirmed)
    }

    /// 提供方这一代结束：它名下的全部作废。返回作废了几个。
    pub fn revoke_gen(&mut self, provider: &str, generation: u64) -> usize {
        let before = self.live.len();
        self.live.retain(|_, l| !(l.provider == provider && l.generation == generation));
        before - self.live.len()
    }

    /// 一个会话结束：它的令牌作废。
    pub fn revoke_conv(&mut self, provider: &str, generation: u64, conv: &str) -> bool {
        let before = self.live.len();
        self.live.retain(|_, l| !l.is(provider, generation, conv));
        before != self.live.len()
    }

    /// 校验。认得、秘密对、提供方认过会话才算数；别的一律 `None`（调用方回 `denied`，不说是哪一样不对）。
    pub fn verify(&self, token: &str) -> Option<Session> {
        let mut parts = token.split('.');
        let (Some(PREFIX), Some(id), Some(secret), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return None;
        };
        let l = self.live.get(id)?;
        if !same(secret, &l.secret) || !l.confirmed {
            return None;
        }
        Some(Session {
            provider: l.provider.clone(),
            generation: l.generation,
            conv: l.conv.clone()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 签一个，并且当提供方已经回了 `ok`。
    fn live(t: &mut Tokens, provider: &str, generation: u64, conv: &str, now: Instant) -> Issued {
        let i = t.issue(provider, generation, Some(conv), now).unwrap();
        assert!(t.confirm(&i.id, None));
        i
    }

    #[test]
    fn issue_confirm_verify_revoke() {
        let mut t = Tokens::default();
        let now = Instant::now();
        let Issued { id, token: tok, pending } = t.issue("finyard.acp", 3, None, now).unwrap();
        assert!(tok.starts_with("fyc1.") && tok.len() == 5 + 16 + 1 + 48 && pending, "{}", tok.len());
        // 还没绑会话：不算数
        assert_eq!(t.verify(&tok), None);
        assert!(t.confirm(&id, Some("c1")));
        let s = t.verify(&tok).unwrap();
        assert_eq!((s.provider.as_str(), s.generation, s.conv.as_str()), ("finyard.acp", 3, "c1"));
        // 不能换绑；认过的不会因为后来一次没成就作废
        assert!(t.confirm(&id, Some("c2")) && !t.discard(&id));
        assert_eq!(t.verify(&tok).unwrap().conv, "c1");
        // 同一个会话再要：同一个，已经认过
        let again = t.issue("finyard.acp", 3, Some("c1"), now).unwrap();
        assert!(again.token == tok && !again.pending);
        // 别的会话、别的代：各是各的。`send` 带着会话号签的，提供方没认以前也不算数
        let other = t.issue("finyard.acp", 3, Some("c2"), now).unwrap();
        assert_eq!(t.verify(&other.token), None);
        assert!(t.confirm(&other.id, Some("回包里写别的会话号也不换")));
        let next_gen = live(&mut t, "finyard.acp", 4, "c1", now).token;
        assert!(other.token != tok && next_gen != tok && t.len() == 3);
        assert_eq!(t.verify(&other.token).unwrap().conv, "c2");
        // 这一代结束：这一代的全作废，下一代的还在
        assert_eq!(t.revoke_gen("finyard.acp", 3), 2);
        assert_eq!((t.verify(&tok), t.verify(&other.token)), (None, None));
        assert_eq!(t.verify(&next_gen).unwrap().generation, 4);
        assert!(t.revoke_conv("finyard.acp", 4, "c1") && t.is_empty());
    }

    #[test]
    fn forged_tokens_are_refused() {
        let mut t = Tokens::default();
        let Issued { id, token: tok, .. } = live(&mut t, "p", 1, "c1", Instant::now());
        let secret = tok.rsplit('.').next().unwrap();
        let flipped = format!("{}{}", &secret[..47], if secret.ends_with('0') { '1' } else { '0' });
        for bad in [
            String::new(),
            "fyc1".into(),
            format!("fyc1.{id}"),
            format!("fyc1.{id}."),
            format!("fyc1.{id}.{flipped}"),
            format!("fyc1.{id}.{}", &secret[..47]),
            format!("fyc0.{id}.{secret}"),
            format!("fyc1.{}.{secret}", "0".repeat(16)),
            format!("{tok}.x"),
            format!(" {tok}"),
        ] {
            assert_eq!(t.verify(&bad), None, "{bad:?}");
        }
        assert!(t.verify(&tok).is_some());
    }

    #[test]
    fn pending_expire_and_cap() {
        let mut t = Tokens::default();
        let t0 = Instant::now();
        let stale = t.issue("p", 1, None, t0).unwrap().id;
        let stale_send = t.issue("p", 1, Some("made-up"), t0).unwrap().id;
        // 一个会话已经有认过的令牌：后来 `start` 又回同一个会话号，新的那个绑不上，作废
        live(&mut t, "p", 1, "c1", t0);
        let dup = t.issue("p", 1, None, t0).unwrap().id;
        assert!(!t.confirm(&dup, Some("c1")) && t.len() == 3);
        // 待定的过了时限：下一次签发时清掉，带不带会话号都一样；认过的不清
        live(&mut t, "p", 1, "c2", t0 + PENDING_TTL);
        assert!(!t.has(&stale) && !t.has(&stale_send) && t.len() == 2);
        // 待定的又给出去一次：时限从这一次重新算
        let again = t.issue("p", 1, Some("c3"), t0).unwrap().id;
        assert_eq!(t.issue("p", 1, Some("c3"), t0 + PENDING_TTL / 2).unwrap().id, again);
        t.issue("p", 1, Some("c1"), t0 + PENDING_TTL).unwrap();
        assert!(t.has(&again) && t.discard(&again));
        for i in t.len()..LIVE_MAX {
            live(&mut t, "p", 1, &format!("x{i}"), t0);
        }
        assert!(t.issue("p", 1, Some("one-too-many"), t0).is_none());
        assert!(t.issue("p", 1, Some("c1"), t0).is_some(), "已经有的照样给回");
    }

    /// 使用方猜中了一个正在起的会话号、抢先发 `send`：占不掉 `start` 自己的那个令牌。
    #[test]
    fn pending_send_cannot_take_a_starting_conv() {
        let mut t = Tokens::default();
        let now = Instant::now();
        let start = t.issue("p", 1, None, now).unwrap();
        let guess = t.issue("p", 1, Some("c1"), now).unwrap();
        assert!(t.confirm(&start.id, Some("c1")));
        assert_eq!(t.verify(&start.token).unwrap().conv, "c1");
        assert!(t.discard(&guess.id) && t.verify(&start.token).is_some());
        // 之后再要，给回认过的那一个
        assert_eq!(t.issue("p", 1, Some("c1"), now).unwrap().token, start.token);
    }
}
