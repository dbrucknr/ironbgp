//! [`OriginatedPages`]: read the originated routes a page at a time, and the
//! same for the best routes, which `list_all_routes` gathers.

use std::{collections::HashSet, num::NonZeroU32};

use crate::{
    DaemonClient, IronbgpClient,
    error::{ClientError, ConvertError},
    proto,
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
/// use ironbgp_client::{OriginatedPages, IronbgpClient};
///
/// # async fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let mut client = IronbgpClient::connect("http://127.0.0.1:50051")?;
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
    cursor: Cursor,
    /// The process the first page came from, once it is read.
    instance: Option<DaemonInstanceId>,
}

#[derive(Default)]
enum Next {
    #[default]
    First,
    At(String),
    Done,
}

/// Where a listing goes on, and every place it has been.
///
/// A daemon that answers with a token it gave before would have the listing go
/// round for ever, gathering the same routes again. The tokens are opaque, so
/// a repeat is the only sign.
#[derive(Default)]
struct Cursor {
    next: Next,
    seen: HashSet<String>,
}

impl Cursor {
    /// The token to ask with, empty for the first page; `None` when every page
    /// has been read.
    fn token(&self) -> Option<&str> {
        match &self.next {
            Next::First => Some(""),
            Next::At(token) => Some(token),
            Next::Done => None,
        }
    }

    /// Moves to the page after the one just read. On a repeated token it stays
    /// where it is, so the listing can never be taken for complete.
    fn advance(&mut self, token: Option<String>) -> Result<(), ConvertError> {
        self.next = match token {
            None => Next::Done,
            Some(token) if self.seen.contains(&token) => {
                return Err(ConvertError::RepeatedPageToken(token));
            }
            Some(token) => {
                self.seen.insert(token.clone());
                Next::At(token)
            }
        };
        Ok(())
    }
}

/// Reads every best route a page at a time, whatever their size.
///
/// A daemon since #115 ends a page before it passes 3 MiB. An older one counts
/// routes only, so a page of large ones can be more than this client decodes:
/// the same page is then asked for with half as many routes, down to one.
pub(crate) struct RoutePages<'a> {
    client: &'a mut IronbgpClient,
    peer_address: String,
    page_size: u32,
    cursor: Cursor,
}

impl<'a> RoutePages<'a> {
    pub(crate) fn new(
        client: &'a mut IronbgpClient,
        peer_address: String,
        page_size: NonZeroU32,
    ) -> Self {
        Self {
            client,
            peer_address,
            page_size: page_size.get(),
            cursor: Cursor::default(),
        }
    }

    /// The next page's routes, or `None` once every page has been read. After
    /// an error the reader is where it was.
    pub(crate) async fn next_page(&mut self) -> Result<Option<Vec<Route>>, ClientError> {
        let Some(token) = self.cursor.token() else {
            return Ok(None);
        };
        let page = loop {
            let request = proto::ListRoutesRequest {
                peer_address: self.peer_address.clone(),
                page_size: self.page_size,
                page_token: token.to_owned(),
            };
            match self.client.rib.list_routes(request).await {
                Ok(page) => break page.into_inner(),
                Err(e) if e.code() == tonic::Code::OutOfRange && self.page_size > 1 => {
                    self.page_size /= 2;
                }
                Err(e) => return Err(e.into()),
            }
        };
        let routes = page
            .routes
            .into_iter()
            .map(Route::try_from)
            .collect::<Result<_, _>>()?;
        self.cursor
            .advance(Some(page.next_page_token).filter(|t| !t.is_empty()))?;
        Ok(Some(routes))
    }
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
            .field("done", &self.cursor.token().is_none())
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
            cursor: Cursor::default(),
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
    /// [`ConvertError::RepeatedPageToken`] if the daemon names a next page it
    /// named before: the listing cannot be completed.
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
        let Some(token) = self.cursor.token() else {
            return Ok(Step::Done);
        };
        let page = self
            .client
            .originated_routes_page(self.page_size, Some(token).filter(|t| !t.is_empty()))
            .await?;
        if !matches!(self.cursor.next, Next::First) && self.instance != page.daemon_instance_id {
            self.cursor.next = Next::Done;
            return Ok(Step::Restarted);
        }
        self.cursor.advance(page.next_page_token)?;
        self.instance = page.daemon_instance_id;
        Ok(Step::Page(page.routes))
    }
}
