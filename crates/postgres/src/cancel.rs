use crate::{Error, Result, Secret, connect::Route, messages::write_without_kind};
use std::time::Duration;
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, time::timeout};

const CODE: i32 = 80_877_102;

/// How long to wait for a server that has to cancel something.
const PATIENCE: Duration = Duration::from_secs(10);

/// Cancels what a connection does.
#[derive(Clone, Debug)]
pub struct Canceller {
    route: Route,
    process: i32,
    key: Secret,
}

impl Canceller {
    pub(crate) fn new(route: Route, process: i32, key: Secret) -> Canceller {
        Canceller { route, process, key }
    }

    /// Asks the server to stop. That takes a connection of its own, because the other one is busy. It's encrypted if the other one is. If a query runs at that moment, it fails with an error for which
    /// [`is_cancelled`](crate::ServerError::is_cancelled) is true. Whoever waits for it still has to read that.
    ///
    /// The server says nothing, so nobody knows whether there was something to cancel. If it takes long to get there, it can also be the next query. So it's safest to close the connection after
    /// that.
    pub async fn cancel(&self) -> Result<()> {
        let mut message = vec![];
        write_without_kind(&mut message, |to| {
            to.extend(CODE.to_be_bytes());
            to.extend(self.process.to_be_bytes());
            to.extend(self.key.bytes());
        });
        let cancelled = timeout(PATIENCE, async {
            let mut stream = self.route.connect().await?.stream;
            stream.write_all(&message).await?;
            stream.flush().await?;
            // It closes the connection once it's done, in whichever way.
            while let Ok(1..) = stream.read(&mut [0; 64]).await {}
            Ok(())
        });
        cancelled.await.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into())).map_err(Error::Lost)
    }
}
