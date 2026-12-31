//! The account service routes views to the worker that owns each live PTY.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    io::{self, AsyncReadExt},
    net::UnixStream,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    auth, fast,
    session::{Lease, Task},
    terminal::{Info, Launch, MAX_INPUT, Operation, Reply},
    wire::{self, Id, Stream},
};

const MAX_TERMINALS: usize = 16;
const MAX_VIEWERS: u8 = 8;

struct Route {
    worker: Lease,
    created: Instant,
    views: AtomicU8,
    finished: AtomicBool,
    stop: CancellationToken,
}

impl Route {
    fn live(&self) -> bool {
        !self.finished.load(Ordering::Acquire) && !self.stop.is_cancelled()
    }
}

type Routes = Arc<Mutex<HashMap<Id, Arc<Route>>>>;

#[derive(Default)]
pub struct Directory {
    entries: Routes,
    stop: CancellationToken,
}

struct Registration(Routes, Id);

impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut entries) = self.0.lock() {
            entries.remove(&self.1);
        }
    }
}

struct View(Arc<Route>);

impl Drop for View {
    fn drop(&mut self) {
        self.0.views.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Directory {
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_ok_and(|entries| entries.is_empty())
    }

    pub fn shutdown(&self) {
        self.stop.cancel();
    }

    fn list(&self) -> Result<Vec<Info>> {
        let entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("terminal directory unavailable"))?;
        let mut list: Vec<_> = entries
            .iter()
            .filter(|(_, r)| r.live())
            .map(|(&id, route)| Info {
                id,
                age: route.created.elapsed().as_secs(),
                viewers: route.views.load(Ordering::Relaxed),
            })
            .collect();
        list.sort_by_key(|s| (s.age, s.id));
        Ok(list)
    }

    fn lookup(&self, id: Option<Id>, history: bool) -> Result<(Id, Arc<Route>)> {
        let entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("terminal directory unavailable"))?;
        let id = match id {
            Some(id) => id,
            None => {
                let mut live = entries.iter().filter(|(_, route)| route.live());
                let (&selected, _) = live.next().context("no live terminals")?;
                ensure!(
                    live.next().is_none(),
                    "multiple terminals, choose an ID from doras ls"
                );
                selected
            }
        };
        let route = entries
            .get(&id)
            .filter(|r| {
                if history {
                    !r.stop.is_cancelled()
                } else {
                    r.live()
                }
            })
            .context("terminal is no longer available")?;
        Ok((id, route.clone()))
    }

    async fn create(&self, worker: Lease, launch: Launch) -> Result<(Id, Arc<Route>)> {
        launch.check()?;
        let id = auth::random()?;
        let route = Arc::new(Route {
            worker,
            created: Instant::now(),
            views: AtomicU8::new(0),
            finished: AtomicBool::new(false),
            stop: self.stop.child_token(),
        });
        let registration = {
            let mut entries = self
                .entries
                .lock()
                .map_err(|_| anyhow::anyhow!("terminal directory unavailable"))?;
            ensure!(
                !self.stop.is_cancelled() && entries.len() < MAX_TERMINALS,
                "terminal limit reached"
            );
            ensure!(!entries.contains_key(&id), "terminal already exists");
            entries.insert(id, route.clone());
            Registration(self.entries.clone(), id)
        };
        let mut local = UnixStream::connect(&route.worker.path).await?;
        wire::send(&mut local, &Task::Start(id, launch)).await?;
        let reply = timeout(
            Duration::from_secs(5),
            wire::receive(&mut local, wire::MAX_LOGIN),
        )
        .await??;
        match reply {
            Reply::Ready(found) if id == found => {}
            Reply::Failed(message) => bail!("{message}"),
            _ => bail!("terminal did not start"),
        }
        let stop = route.stop.clone();
        tokio::spawn(async move {
            // this socket outlives every remote route. EOF closes the PTY on either end
            tokio::select! {
                _ = stop.cancelled() => {}
                _ = local.read_u8() => {}
            }
            drop(registration);
        });
        Ok((id, route))
    }

    pub async fn request(
        &self,
        op: Operation,
        lease: Lease,
        stream: &mut Stream,
        datagrams: Option<quinn::Connection>,
        number: u64,
    ) -> Result<()> {
        let (id, route, size) = match op {
            Operation::List => return wire::send(stream, &Reply::Sessions(self.list()?)).await,
            Operation::Close(id) => {
                self.lookup(Some(id), false)?.1.stop.cancel();
                return wire::send(stream, &Reply::Closed).await;
            }
            Operation::History { id, from, to } => {
                let (_, route) = self.lookup(Some(id), true)?;
                stream.background();
                let mut local = UnixStream::connect(&route.worker.path).await?;
                wire::send(&mut local, &Task::History(id, from, to)).await?;
                io::copy(&mut local, stream).await?;
                return Ok(());
            }
            Operation::Open(launch) => {
                let size = launch.size;
                let (id, route) = self.create(lease, launch).await?;
                (id, route, size)
            }
            Operation::Attach { id, size } => {
                let (id, route) = self.lookup(id, false)?;
                (id, route, size.check()?)
            }
        };
        route
            .views
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < MAX_VIEWERS).then_some(n + 1)
            })
            .map_err(|_| anyhow::anyhow!("too many terminal viewers"))?;
        let _view = View(route.clone());
        let mut local = UnixStream::connect(&route.worker.path).await?;
        wire::send(
            &mut local,
            &Task::View(id, size, datagrams.as_ref().map(quinn::Connection::rtt)),
        )
        .await?;
        // the first picture follows at once, so this can travel with it
        let mut first = Some(Reply::View { id, number });
        let (mut nr, mut nw) = io::split(stream);
        let (mut lr, lw) = local.split();
        let mut copies = fast::Copies::new(datagrams.clone(), number);
        let paint = async {
            loop {
                // the worker drops a stalled view but keeps its terminal. end the
                // stream without a refusal so that the client can log in again
                let Ok(frame) = wire::receive::<Reply>(&mut lr, wire::MAX_REQUEST).await else {
                    return Ok(());
                };
                if let Some(view) = first.take()
                    && !matches!(frame, Reply::Failed(_))
                {
                    wire::send(&mut nw, &view).await?;
                }
                if matches!(frame, Reply::Refresh { .. }) {
                    if !copies.refresh(&frame) {
                        wire::send(&mut nw, &Reply::Pong).await?;
                    }
                    continue;
                }
                // a dead viewer can delay cleanup. stop offering a finished
                // terminal for attachment before exposing its exit status
                if matches!(frame, Reply::Exit { .. }) {
                    route.finished.store(true, Ordering::Release);
                }
                wire::send(&mut nw, &frame).await?;
                copies.sent(&frame, fast::Policy::OnLoss);
                if matches!(frame, Reply::Detached(_)) {
                    return Ok(());
                }
                if matches!(frame, Reply::Exit { .. } | Reply::Failed(_)) {
                    // the worker may still be serving final scrollback pages
                    let _ = lr.read_u8().await;
                    return Ok(());
                }
            }
        };
        // returning on either EOF releases a dead viewer immediately
        tokio::select! {
            _ = fast::receive(&mut nr, datagrams, number, MAX_INPUT + 32, lw) => Ok(()),
            result = paint => result,
        }
    }
}
