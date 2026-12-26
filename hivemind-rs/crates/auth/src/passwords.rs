//! Password checks with a bounded cost and a bounded number of guesses.
//!
//! Every client reaches this through Nodepool, whatever website or console it came from, so this is where guessing one
//! account's password has to stop. The counts are kept in memory: a restart forgives them.

use anyhow::Result;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The cost of a new password hash.
const COST: u32 = 12;
/// Wrong passwords an account may get in a row before each further one has to wait.
const GUESSES: f64 = 10.0;
/// How long it takes until one more guess is allowed.
const GUESS_EVERY: Duration = Duration::from_secs(90);
/// Accounts counted at most.
const COUNTED_ACCOUNTS: usize = 100_000;
/// How long a check waits for a processor.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(10);

/// A password check that was not made. The message is for the person who signs in.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    TooManyGuesses { minutes: u64 },
    Busy,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyGuesses { minutes: 1 } => {
                write!(f, "Too many wrong passwords. Try again in 1 minute.")
            }
            Self::TooManyGuesses { minutes } => write!(
                f,
                "Too many wrong passwords. Try again in {minutes} minutes."
            ),
            Self::Busy => write!(f, "Sign-in is busy. Try again in a moment."),
        }
    }
}

impl std::error::Error for Refused {}

#[derive(Clone, Copy)]
struct Guesses {
    count: f64,
    at: Instant,
}

impl Guesses {
    fn left_at(self, now: Instant) -> f64 {
        let forgiven = now.duration_since(self.at).as_secs_f64() / GUESS_EVERY.as_secs_f64();
        (self.count - forgiven).max(0.0)
    }
}

pub struct Passwords {
    /// By a keyed hash of the account name, so that a long name takes no more room.
    guesses: Mutex<HashMap<u64, Guesses>>,
    key: RandomState,
    processors: Arc<Semaphore>,
}

impl Default for Passwords {
    fn default() -> Self {
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        Self {
            guesses: Mutex::default(),
            key: RandomState::new(),
            // The rest of Nodepool keeps the other half.
            processors: Arc::new(Semaphore::new((processors / 2).max(1))),
        }
    }
}

/// One counted guess at an account's password.
pub struct Guess<'a> {
    passwords: &'a Passwords,
    account: u64,
    processor: OwnedSemaphorePermit,
}

impl Passwords {
    /// Counts a guess, before anything about the account is read.
    pub async fn guess(&self, username: &str) -> Result<Guess<'_>, Refused> {
        let account = self.key.hash_one(username.trim().to_lowercase());
        // A refusal costs no processor time, and does not wait for any.
        self.count(account, 0.0, Instant::now())?;
        let processor = self.processor().await?;
        self.count(account, 1.0, Instant::now())?;
        Ok(Guess {
            passwords: self,
            account,
            processor,
        })
    }

    async fn processor(&self) -> Result<OwnedSemaphorePermit, Refused> {
        let permit = self.processors.clone().acquire_owned();
        match tokio::time::timeout(QUEUE_TIMEOUT, permit).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(Refused::Busy),
        }
    }

    fn count(&self, account: u64, guesses: f64, now: Instant) -> Result<(), Refused> {
        let mut counted = self.lock();
        let count = counted
            .get(&account)
            .map_or(0.0, |guesses| guesses.left_at(now));
        if count > GUESSES - 1.0 {
            let wait = GUESS_EVERY.mul_f64(count - (GUESSES - 1.0));
            return Err(Refused::TooManyGuesses {
                minutes: wait.as_secs().div_ceil(60).max(1),
            });
        }
        if guesses > 0.0 {
            if counted.len() >= COUNTED_ACCOUNTS {
                // Names tried once or twice make room before an account that is really being guessed.
                counted.retain(|_, guesses| guesses.left_at(now) > 2.0);
                if counted.len() >= COUNTED_ACCOUNTS {
                    counted.clear();
                }
            }
            let count = count + guesses;
            counted.insert(account, Guesses { count, at: now });
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Guesses>> {
        self.guesses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The hash to store for a new password.
    pub async fn hash(&self, password: &str) -> Result<String> {
        let processor = self.processor().await?;
        let password = password.to_owned();
        Ok(tokio::task::spawn_blocking(move || {
            let _processor = processor;
            bcrypt::hash(password, COST)
        })
        .await??)
    }
}

impl Guess<'_> {
    /// Whether this is the password. With no account it takes the same time and says no.
    pub async fn check(self, password: &str, hash: Option<&str>) -> bool {
        static NOBODY: OnceLock<String> = OnceLock::new();
        let Self {
            passwords,
            account,
            processor,
        } = self;
        let password = password.to_owned();
        let hash = hash.map(str::to_owned);
        let right = tokio::task::spawn_blocking(move || {
            let _processor = processor;
            match hash {
                Some(hash) => bcrypt::verify(password, &hash).unwrap_or(false),
                None => {
                    let nobody =
                        NOBODY.get_or_init(|| bcrypt::hash("nobody", COST).unwrap_or_default());
                    let _ = bcrypt::verify(password, nobody);
                    false
                }
            }
        })
        .await
        .unwrap_or(false);
        if right {
            // Only this guess is given back, so an owner who signs in does not renew somebody else's guesses.
            if let Some(guesses) = passwords.lock().get_mut(&account) {
                guesses.count = (guesses.count - 1.0).max(0.0);
            }
        }
        right
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn guessing_one_account_stops_and_the_others_can_still_sign_in() {
        let passwords = Passwords::default();
        let hash = bcrypt::hash("right", 4).unwrap();
        for _ in 0..GUESSES as usize {
            let guess = passwords.guess("alice").await.unwrap();
            assert!(!guess.check("wrong", Some(&hash)).await);
        }
        assert!(matches!(
            passwords.guess(" ALICE").await,
            Err(Refused::TooManyGuesses { minutes: 1..=2 })
        ));
        let bob = passwords.guess("bob").await.unwrap();
        assert!(bob.check("right", Some(&hash)).await);
    }

    #[tokio::test]
    async fn signing_in_often_uses_up_no_guesses() {
        let passwords = Passwords::default();
        let hash = bcrypt::hash("right", 4).unwrap();
        for _ in 0..3 * GUESSES as usize {
            let guess = passwords.guess("alice").await.unwrap();
            assert!(guess.check("right", Some(&hash)).await);
        }
    }

    #[test]
    fn guesses_come_back_one_at_a_time() {
        let passwords = Passwords::default();
        let start = Instant::now();
        for _ in 0..GUESSES as usize {
            passwords.count(1, 1.0, start).unwrap();
        }
        assert!(passwords.count(1, 1.0, start).is_err());
        let later = start + GUESS_EVERY + Duration::from_secs(1);
        passwords.count(1, 1.0, later).unwrap();
        assert!(passwords.count(1, 1.0, later).is_err());
    }

    #[test]
    fn a_flood_of_names_does_not_free_a_guessed_account() {
        let passwords = Passwords::default();
        let now = Instant::now();
        for _ in 0..GUESSES as usize {
            passwords.count(u64::MAX, 1.0, now).unwrap();
        }
        for name in 0..COUNTED_ACCOUNTS as u64 + 10 {
            passwords.count(name, 1.0, now).unwrap();
        }
        assert!(passwords.lock().len() < COUNTED_ACCOUNTS);
        assert!(passwords.count(u64::MAX, 1.0, now).is_err());
    }
}
