//! The thread the driver lives on.

use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::time::Duration;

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
    /// `make` runs on the driver's own thread, which the objects of the Mac stay on.
    pub fn new<D: Driver>(make: impl FnOnce() -> D + Send + 'static) -> std::io::Result<Self> {
        let (requests, queue) = mpsc::sync_channel::<Request>(8);
        let features = Arc::new(RwLock::new(Vec::new()));
        let known = features.clone();
        let (ready, is_ready) = mpsc::channel();
        std::thread::Builder::new().name("driver".into()).spawn(move || {
            let mut driver = make();
            let update = |driver: &mut D| {
                let now = driver.features();
                *known.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = now;
            };
            update(&mut driver);
            let _ = ready.send(());
            loop {
                match queue.recv_timeout(CHECK) {
                    // Nobody waits for it any more, so nobody would learn what it did.
                    Ok((_, answer)) if answer.is_closed() => {}
                    Ok((action, answer)) => {
                        let _ = answer.send(driver.perform(&action));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => update(&mut driver),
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
        result.await.unwrap_or_else(|_| {
            Err(Refusal { acted: true, ..Refusal::new(ErrorCode::Internal, "the action stopped halfway") })
        })
    }
}
