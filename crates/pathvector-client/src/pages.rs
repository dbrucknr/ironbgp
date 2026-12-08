//! [`OriginatedPages`]: read the originated routes a page at a time.

use std::num::NonZeroU32;

use crate::{
    DaemonClient,
    error::ClientError,
    types::{DaemonInstanceId, Route},
};

/// Reads every originated route, one page at a time, from one daemon
/// process.
///
/// [`DaemonClient::originated_routes`] gathers every page into one `Vec`; for
/// a large table that is the whole table in memory at once. This reader holds
/// one page: [`next_page`](Self::next_page) returns at most `page_size`
/// routes, and the caller decides what to keep. It works through any
/// [`DaemonClient`], so a test fake that answers
/// [`originated_routes_page`](DaemonClient::originated_routes_page) drives it
/// too.
///
/// Every page must come from the same daemon process. Originated routes do not
/// survive a restart, so a read that spans one would mix two tables: when a
/// page names another process, `next_page` fails with `ABORTED` and the reader
/// ends. Start a new one to read the new table. As with
/// [`originated_routes`](DaemonClient::originated_routes), a change made while
/// the pages are read may or may not be included.
///
/// # Examples
///
/// ```no_run
/// use std::num::NonZeroU32;
/// use pathvector_client::{OriginatedPages, PathvectorClient};
///
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let mut client = PathvectorClient::connect("http://127.0.0.1:50051")?;
/// let mut pages = OriginatedPages::new(&mut client, NonZeroU32::new(1000).unwrap());
/// let mut count = 0;
/// while let Some(routes) = pages.next_page().await? {
///     count += routes.len();
/// }
/// println!("{count} routes from {:?}", pages.daemon_instance_id());
/// # Ok(())
/// # }
/// ```
pub struct OriginatedPages<'a, C> {
    client: &'a mut C,
    page_size: NonZeroU32,
    /// Where the next page starts.
    next: Next,
    /// The process the first page came from, once it is read.
    instance: Option<DaemonInstanceId>,
}

enum Next {
    First,
    At(String),
    Done,
}

/// What one request found.
pub(crate) enum Step {
    Page(Vec<Route>),
    /// The page came from another process than the first; nothing of it is
    /// returned, and the reader has ended.
    Restarted,
    Done,
}

impl<C> std::fmt::Debug for OriginatedPages<'_, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OriginatedPages")
            .field("page_size", &self.page_size)
            .field("done", &matches!(self.next, Next::Done))
            .field("instance", &self.instance)
            .finish_non_exhaustive()
    }
}

impl<'a, C: DaemonClient> OriginatedPages<'a, C> {
    /// A reader that asks for `page_size` routes at a time.
    pub fn new(client: &'a mut C, page_size: NonZeroU32) -> Self {
        Self {
            client,
            page_size,
            next: Next::First,
            instance: None,
        }
    }

    /// The next page's routes, or `None` once every page has been read.
    ///
    /// A page holds at most `page_size` routes and may hold fewer, even none,
    /// when the daemon ends it early by encoded size. After an error from the
    /// daemon, calling again asks for the same page again.
    ///
    /// # Errors
    ///
    /// As [`DaemonClient::originated_routes_page`], and [`ClientError::Rpc`]
    /// with `ABORTED` if this page came from another daemon process than the
    /// first: the daemon restarted, and the reader has ended.
    pub async fn next_page(&mut self) -> Result<Option<Vec<Route>>, ClientError> {
        match self.step().await? {
            Step::Page(routes) => Ok(Some(routes)),
            Step::Done => Ok(None),
            Step::Restarted => Err(ClientError::Rpc(tonic::Status::aborted(
                "the daemon restarted while its originated routes were read: start again",
            ))),
        }
    }

    /// The daemon process the pages come from, once the first page is read.
    /// `None` before then, and from a daemon too old to say.
    #[must_use]
    pub fn daemon_instance_id(&self) -> Option<&DaemonInstanceId> {
        self.instance.as_ref()
    }

    pub(crate) async fn step(&mut self) -> Result<Step, ClientError> {
        let (first, token) = match &self.next {
            Next::Done => return Ok(Step::Done),
            Next::First => (true, None),
            Next::At(token) => (false, Some(token.as_str())),
        };
        let page = self
            .client
            .originated_routes_page(self.page_size, token)
            .await?;
        if !first && self.instance != page.daemon_instance_id {
            self.next = Next::Done;
            return Ok(Step::Restarted);
        }
        self.instance = page.daemon_instance_id;
        self.next = page.next_page_token.map_or(Next::Done, Next::At);
        Ok(Step::Page(page.routes))
    }
}
