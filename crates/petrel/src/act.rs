//! The thread the driver lives on.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use petrel_proto::{ErrorCode, FeatureState};
use tokio::sync::oneshot;

use crate::driver::{Action, Driver, Refusal};

type Request = (Action, oneshot::Sender<Result<(), Refusal>>);

pub struct Hands {
    requests: mpsc::SyncSender<Request>,
    features: Arc<RwLock<Vec<FeatureState>>>,
}

/// How often is checked whether a permission was given or taken away.
const CHECK: Duration = Duration::from_secs(60);

impl Hands {
    /// `make` runs on the driver's own thread, which the objects of the Mac stay on. It runs again when
    /// a driver panicked, whose state is then not to be trusted.
    pub fn new<D: Driver>(mut make: impl FnMut() -> D + Send + 'static) -> std::io::Result<Self> {
        let (requests, queue) = mpsc::sync_channel::<Request>(8);
        let features = Arc::new(RwLock::new(Vec::new()));
        let known = features.clone();
        let (ready, is_ready) = mpsc::channel();
        std::thread::Builder::new().name("driver".into()).spawn(move || {
            let mut driver = make();
            let mut checked = None;
            let mut ready = Some(ready);
            loop {
                if checked.is_none_or(|checked: Instant| checked.elapsed() >= CHECK) {
                    if let Some(now) = attempt(&mut driver, &mut make, |driver| driver.features()) {
                        *known.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = now;
                    }
                    checked = Some(Instant::now());
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                }
                let next = attempt(&mut driver, &mut make, |driver| driver.idle()).flatten();
                let since = checked.map_or(CHECK, |checked| checked.elapsed());
                match queue.recv_timeout(next.unwrap_or(CHECK).min(CHECK.saturating_sub(since))) {
                    // Nobody waits for it any more, so nobody would learn what it did. The end of typing
                    // is wanted all the more then.
                    Ok((action, answer))
                        if answer.is_closed() && !matches!(action, Action::Typing { typing: false, .. }) => {}
                    Ok((action, answer)) => {
                        let done = attempt(&mut driver, &mut make, |driver| driver.perform(&action));
                        let _ = answer.send(done.unwrap_or_else(|| Err(halfway())));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        })?;
        let _ = is_ready.recv();
        Ok(Self { requests, features })
    }

    pub fn features(&self) -> Vec<FeatureState> {
        self.features.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    pub async fn perform(&self, action: Action) -> Result<(), Refusal> {
        let (answer, result) = oneshot::channel();
        self.requests
            .try_send((action, answer))
            .map_err(|_| Refusal::new(ErrorCode::Busy, "the Mac is still busy with other actions"))?;
        result.await.unwrap_or_else(|_| Err(halfway()))
    }
}

fn halfway() -> Refusal {
    Refusal { acted: true, ..Refusal::new(ErrorCode::Internal, "the action stopped halfway") }
}

/// `None` when the driver panicked. There is a new one then.
fn attempt<D, T>(driver: &mut D, make: &mut impl FnMut() -> D, work: impl FnOnce(&mut D) -> T) -> Option<T> {
    let done = catch_unwind(AssertUnwindSafe(|| work(driver)));
    if done.is_err() {
        tracing::error!("the driver of Messages stopped halfway, and starts again");
        *driver = make();
    }
    done.ok()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use petrel_proto::Chat;

    use super::*;

    /// Panics at a new conversation, and has to be asked again after typing.
    struct Fragile {
        made: u32,
        ended: Arc<AtomicU32>,
        typing: bool,
    }

    impl Driver for Fragile {
        fn features(&mut self) -> Vec<FeatureState> {
            vec![]
        }

        fn perform(&mut self, action: &Action) -> Result<(), Refusal> {
            match action {
                Action::Compose { .. } => panic!("on purpose"),
                Action::Typing { typing, .. } => {
                    self.typing = *typing;
                    self.ended.fetch_add(u32::from(!typing), Ordering::SeqCst);
                    Ok(())
                }
                _ => Err(Refusal::new(ErrorCode::Failed, self.made.to_string())),
            }
        }

        fn idle(&mut self) -> Option<Duration> {
            self.typing.then(|| {
                self.typing = false;
                self.ended.fetch_add(100, Ordering::SeqCst);
                Duration::from_millis(1)
            })
        }
    }

    fn hands() -> (Hands, Arc<AtomicU32>) {
        let ended = Arc::new(AtomicU32::new(0));
        let (mut made, count) = (0, ended.clone());
        let make = move || {
            made += 1;
            Fragile { made, ended: count.clone(), typing: false }
        };
        (Hands::new(make).unwrap(), ended)
    }

    fn chat() -> Chat {
        let chat = r#"{"guid":"any;-;1","identifier":"1","service":"iMessage","is_group":false,"members":[]}"#;
        serde_json::from_str(chat).unwrap()
    }

    #[tokio::test]
    async fn makes_a_new_driver_when_one_panics() {
        let (hands, _) = hands();
        let refusal = hands.perform(Action::Compose { addresses: vec![], text: String::new() }).await.unwrap_err();
        assert_eq!((refusal.code, refusal.acted), (ErrorCode::Internal, true));
        assert_eq!(hands.perform(Action::Delete { chat: chat() }).await.unwrap_err().message, "2");
    }

    #[tokio::test]
    async fn ends_typing_though_nobody_waits_for_it() {
        let (hands, ended) = hands();
        for typing in [false, true] {
            let (answer, _) = oneshot::channel();
            hands.requests.send((Action::Typing { chat: chat(), typing }, answer)).unwrap();
        }
        let _ = hands.perform(Action::Delete { chat: chat() }).await;
        assert_eq!(ended.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn gives_the_driver_time_between_actions() {
        let (hands, ended) = hands();
        hands.perform(Action::Typing { chat: chat(), typing: true }).await.unwrap();
        let _ = hands.perform(Action::Delete { chat: chat() }).await;
        assert_eq!(ended.load(Ordering::SeqCst), 100);
    }
}
