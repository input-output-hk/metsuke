//! What the server answers, as values: the POST route submissions arrive on,
//! whose headers decode into an `authority::Signed`, the two GET routes a
//! developer pulls the archive back out through (`developer`), and what
//! `instructions` renders and serves.
//!
//! No transport type appears here. `answer` takes a decoded `Request` and
//! returns an `Answer`, so every route's answer is reachable from a test
//! without a socket; `serve` is the only module that knows what carried it,
//! and words the refusals only it can reach.
//!
//! TLS belongs to the reverse proxy in front of this
//! (docs/research/endpoint-protection.md, Transport), as does any IP-keyed
//! limit (same doc, cost asymmetry and abuse handling). This layer knows only
//! pool ids and developer accounts. The proxy is defence in depth and
//! nothing more: what the server refuses on its own it refuses with nothing in
//! front of it (`config::HttpConfig`).

use metsuke_wire::envelope::PoolId;
use metsuke_wire::journal::{ERR, INFO, WARNING};
use time::OffsetDateTime;

use crate::archive::{ArchiveError, Attestation, Bytes, List, ObjectStream, Store};
use crate::authority::{Attributed, AttributionError};
use crate::developer::{self, Developer, Filters, Unauthorized};
use crate::instructions;
use crate::intake::{IngestError, Intake, Rejection};
use crate::metrics::{self, Metrics};
use crate::refusal::Refusal;

/// Where submissions arrive.
pub const SUBMIT_PATH: &str = "/v1/submit";

/// What every refusal and every unrouted answer is written as.
const TEXT_PLAIN: &str = "text/plain; charset=utf-8";

/// The developer routes and the field a download names its object in
/// (`metsuke_wire::http`), re-exported so a route reads off one name here.
pub use metsuke_wire::http::{KEY_FIELD, OBJECT_PATH, SUBMISSIONS_PATH};

/// The methods a route takes. Anything else is one value: a refusal names the
/// method the route accepts, never the one that was tried.
///
/// `Head` reaches only the routes that answer from bytes already in hand. It
/// is the method a link checker, an uptime monitor and `curl -I` use, and the
/// download is deliberately not among them: a HEAD there would cost the
/// archive read its answer then throws away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Post,
    Other,
}

/// A request with its transport decoded.
#[derive(Debug)]
pub struct Request {
    pub method: Method,
    /// The target as sent, path and query together: the filters and the object
    /// key are read off it (`developer::Filters`).
    pub target: String,
    /// The signing headers, decoded once by whoever built this, because
    /// whether they decode is also what decides if a body is worth reading
    /// (`serve::handle`). `Err` names the first header that did not decode.
    pub submission: Result<Attributed, AttributionError>,
    pub authorization: Option<String>,
    pub body: Vec<u8>,
}

impl Request {
    /// Whether this is a submission, which is the one route whose refusals
    /// are counted (`refuse_submission`).
    pub fn is_submission(&self) -> bool {
        self.method == Method::Post && self.path() == SUBMIT_PATH
    }

    /// The route the target names, which is the target up to its query.
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }
}

/// What the server writes back. `headers` carries what a status needs beside
/// the body, which so far is the 401's challenge. Whose request it was is a
/// parameter of the refusal, not a field: nothing a client reads carries it,
/// and `serve` already holds it (`serve::handle`).
pub struct Answer {
    pub status: u16,
    pub content_type: &'static str,
    pub body: AnswerBody,
    pub headers: Vec<(&'static str, String)>,
}

/// What an answer's body is made of. Every refusal and every generated page is
/// bytes this server already holds; only the download is an archive read
/// (`archive::Bytes`).
pub enum AnswerBody {
    Bytes(bytes::Bytes),
    Stream(Box<ObjectStream>),
}

/// One rendered document, answered.
fn html(body: bytes::Bytes) -> Answer {
    Answer {
        status: 200,
        content_type: "text/html; charset=utf-8",
        body: AnswerBody::Bytes(body),
        headers: Vec::new(),
    }
}

/// The rendered documents as they are sent. `Bytes` rather than the `String`
/// they came from, so a GET clones a refcount and not the document
/// (metsuke-jfb.27).
pub struct Pages {
    traces_url: url::Url,
    quickstart: bytes::Bytes,
    details: bytes::Bytes,
    analysis: bytes::Bytes,
    files: Vec<Served>,
}

/// One downloadable, as sent. The content type travels with it: the configs and
/// units are text an operator may read in a browser, and the agent builds are
/// not.
struct Served {
    name: String,
    bytes: bytes::Bytes,
    content_type: &'static str,
}

impl From<instructions::Pages> for Pages {
    fn from(pages: instructions::Pages) -> Pages {
        Pages {
            traces_url: pages.traces_url,
            quickstart: bytes::Bytes::from(pages.quickstart),
            details: bytes::Bytes::from(pages.details),
            analysis: bytes::Bytes::from(pages.analysis),
            files: pages
                .files
                .into_iter()
                .map(|file| Served {
                    name: file.name,
                    bytes: bytes::Bytes::from(file.bytes),
                    content_type: file.content_type,
                })
                .collect(),
        }
    }
}

impl Pages {
    fn file(&self, name: &str) -> Option<&Served> {
        self.files.iter().find(|served| served.name == name)
    }
}

/// One request answered. Blocking, because it stores to and reads from the
/// archive (`serve::bind`).
pub fn answer<A: Store + Bytes + List>(
    intake: &Intake<A>,
    developer: &Developer,
    pages: &Pages,
    request: Request,
) -> Answer {
    let path = request.path().to_string();
    match path.as_str() {
        // Unauthenticated, all three: they are what a reader reads before they
        // have anything to authenticate with. That is the whole point of the
        // analysis page too, which is where a developer is told an account is
        // needed and who issues one.
        instructions::PATH => match request.method {
            Method::Get | Method::Head => html(pages.quickstart.clone()),
            _ => wrong_method(instructions::PATH, GET_HEAD),
        },
        instructions::DETAILS_PATH => match request.method {
            Method::Get | Method::Head => html(pages.details.clone()),
            _ => wrong_method(instructions::DETAILS_PATH, GET_HEAD),
        },
        instructions::ANALYSIS_PATH => match request.method {
            Method::Get | Method::Head => html(pages.analysis.clone()),
            _ => wrong_method(instructions::ANALYSIS_PATH, GET_HEAD),
        },
        // The files the page links, under the names it links them by. A name
        // outside the shipped set is a 404 naming none of them: what is served
        // here is a fixed table, not a path an operator's request selects.
        served if served.starts_with(instructions::FILES_PREFIX) => match request.method {
            Method::Get | Method::Head => {
                match pages.file(&served[instructions::FILES_PREFIX.len()..]) {
                    Some(file) => Answer {
                        status: 200,
                        content_type: file.content_type,
                        body: AnswerBody::Bytes(file.bytes.clone()),
                        headers: Vec::new(),
                    },
                    None => refuse(None, 404, "no such file".to_string()),
                }
            }
            _ => wrong_method(instructions::FILES_PREFIX, GET_HEAD),
        },
        instructions::ICON_PATH | instructions::ICON_LEGACY_PATH => match request.method {
            Method::Get | Method::Head => Answer {
                status: 200,
                content_type: instructions::ICON_CONTENT_TYPE,
                body: AnswerBody::Bytes(bytes::Bytes::from_static(instructions::ICON.as_bytes())),
                headers: Vec::new(),
            },
            _ => wrong_method(&path, GET_HEAD),
        },
        SUBMIT_PATH => match request.method {
            Method::Post => submit(intake, pages, request),
            _ => wrong_method(SUBMIT_PATH, "POST"),
        },
        // Authentication comes before the method check: answering 405 first
        // would confirm the route exists to a client that never presented a
        // credential.
        SUBMISSIONS_PATH | OBJECT_PATH => {
            let account = match developer.authorize(request.authorization.as_deref()) {
                Ok(account) => account,
                Err(error) => return challenge(&path, &error),
            };
            if request.method != Method::Get {
                return wrong_method(&path, "GET");
            }
            // Who read what, which is the account's whole point: a refusal
            // names one and so does the request that was allowed.
            eprintln!("{INFO}{account} is reading {path}");
            match path.as_str() {
                SUBMISSIONS_PATH => listing(intake, developer, &request.target),
                _ => object(intake, &request.target),
            }
        }
        _ => refuse(
            None,
            404,
            format!("no route {path}, submissions go to {SUBMIT_PATH}"),
        ),
    }
}

/// What the metrics listener answers, which is one route and nothing else.
/// Unlogged, unlike `refuse`: only this host reaches it, and a scraper's
/// wrong path is not a refusal anyone needs in the journal.
pub fn scrape(metrics: &Metrics, method: Method, path: &str) -> Answer {
    match (path, method) {
        (metrics::PATH, Method::Get | Method::Head) => Answer {
            content_type: metrics::CONTENT_TYPE,
            ..plain(200, metrics.render())
        },
        (metrics::PATH, _) => allowing(
            plain(405, format!("{} takes {GET_HEAD}", metrics::PATH)),
            GET_HEAD,
        ),
        _ => plain(
            404,
            format!("no route {path}, metrics are at {}", metrics::PATH),
        ),
    }
}

/// Everything a 401 says to the client. One string for every reason, so the
/// body cannot tell a wrong password from a missing header.
pub const UNAUTHORIZED_BODY: &str = "credentials required";

/// The 401 both developer routes answer. Carries the challenge, so a browser
/// or `curl -u` knows what to send, and puts the reason in the log alone.
fn challenge(path: &str, error: &Unauthorized) -> Answer {
    let mut answer = refuse_withholding(
        None,
        401,
        UNAUTHORIZED_BODY.to_string(),
        Some(format!("{path}: {error}")),
    );
    answer.headers.push((
        "www-authenticate",
        format!("Basic realm=\"{}\", charset=\"UTF-8\"", developer::REALM),
    ));
    answer
}

/// One page of the archive listing as JSON, bounded by `list_max_rows`. The
/// filters go upstream as they arrived and the answer says whether there is
/// more after the last key (`archive::Page`).
fn listing<A: Store + Bytes + List>(
    intake: &Intake<A>,
    developer: &Developer,
    target: &str,
) -> Answer {
    let filters = match Filters::parse(target) {
        Ok(filters) => filters,
        Err(error) => return refuse(None, 400, error.to_string()),
    };
    match intake
        .archive()
        .page(&filters.prefix, &filters.after, developer.list_max_rows())
    {
        Ok(listing) => Answer {
            status: 200,
            content_type: "application/json",
            body: AnswerBody::Bytes(developer::page(listing).into_bytes().into()),
            headers: Vec::new(),
        },
        Err(error) => unavailable(None, "the archive cannot be listed", &error.to_string()),
    }
}

/// One object, as the bytes that were archived. No existence check first: the
/// archive is the only account of what it holds, so its own 404 is the answer.
fn object<A: Store + Bytes>(intake: &Intake<A>, target: &str) -> Answer {
    let key = match developer::query_value(target, KEY_FIELD) {
        Ok(key) => key,
        Err(error) => return refuse(None, 400, error.to_string()),
    };
    if key.is_empty() {
        return refuse(None, 400, format!("name the object in ?{KEY_FIELD}="));
    }
    match intake.archive().reader(&key) {
        Ok(stream) => Answer {
            status: 200,
            // RFC 8878: the body is the zstd the pool signed, so a developer
            // decompresses it themselves.
            content_type: "application/zstd",
            // The same two headers the pool sent, going back out beside the
            // same bytes: a download without them is bytes a consumer can
            // check nothing about, and the archive is the only account of
            // what it holds (ADR 0005).
            headers: attested(&stream.attestation),
            body: AnswerBody::Stream(Box::new(stream)),
        },
        Err(ArchiveError::NoSuchObject { .. }) => refuse(None, 404, "no such object".to_string()),
        Err(error) => unavailable(None, "the archive cannot be read", &error.to_string()),
    }
}

/// The download's own headers, which are the submission's two read back out
/// of the archive. Empty where the archive holds none: what a consumer does
/// about bytes it cannot check is its own to decide, and refusing the
/// download would only withhold the bytes as well.
fn attested(attestation: &Option<Attestation>) -> Vec<(&'static str, String)> {
    attestation
        .as_ref()
        .map(|attestation| attestation.headers().to_vec())
        .unwrap_or_default()
}

/// The 5xx every use of the archive answers with: a body saying which use
/// failed, and a log line saying how. The detail names the bucket, the
/// endpoint or the archive root, and none of that is a client's to read. A
/// pool id is public, so being on the allowlist is no reason to be told.
fn unavailable(signer: Option<PoolId>, reason: &str, withheld: &str) -> Answer {
    refuse_withholding(signer, 503, reason.to_string(), Some(withheld.to_string()))
}

fn submit<A: Store>(intake: &Intake<A>, pages: &Pages, request: Request) -> Answer {
    let headers = match request.submission {
        Ok(headers) => headers,
        Err(error) => {
            return refuse_submission(intake.metrics(), pages, None, Rejection::from(error).into());
        }
    };
    let claimed = headers.pool_id();
    let submission = headers.over(&request.body);
    match intake.submit(&submission, OffsetDateTime::now_utc()) {
        Ok(ack) => Answer {
            status: 200,
            content_type: "application/json",
            body: AnswerBody::Bytes(
                serde_json::to_vec(&ack)
                    .expect("an Ack of two strings serializes")
                    .into(),
            ),
            headers: Vec::new(),
        },
        Err(error) => refuse_submission(intake.metrics(), pages, Some(claimed), error),
    }
}

/// Every refusal of the submission route, whichever layer caught it: counted
/// by its reason, then answered with that reason's status. With `panicked`,
/// the one way to refuse a submission, so none can be answered and go
/// uncounted. The archive's failure is withheld as `unavailable` withholds it.
pub fn refuse_submission(
    metrics: &Metrics,
    pages: &Pages,
    signer: Option<PoolId>,
    error: IngestError,
) -> Answer {
    let refusal = Refusal::from(&error);
    metrics.refused(refusal);
    let status = refusal.status();
    match error {
        IngestError::Rejected(rejection @ Rejection::UpdateRequired { .. }) => refuse(
            signer,
            status,
            format!("{rejection} Check filters at {}", pages.traces_url),
        ),
        IngestError::Rejected(rejection) => refuse(signer, status, rejection.to_string()),
        IngestError::Archive(error) => refuse_withholding(
            signer,
            status,
            "the archive cannot be written".to_string(),
            Some(error.to_string()),
        ),
    }
}

/// What a request whose answer panicked gets, on any route: a 503 rather
/// than a dropped connection the client would read as a network fault.
/// `submission` holds the counters where the request was a submission.
pub fn panicked(submission: Option<&Metrics>) -> Answer {
    if let Some(metrics) = submission {
        metrics.refused(Refusal::Panicked);
    }
    refuse(
        None,
        Refusal::Panicked.status(),
        "the server could not answer".to_string(),
    )
}

/// What the read-only routes take. HEAD is answered as its GET (`serve`).
const GET_HEAD: &str = "GET, HEAD";

/// A known route reached with a method it does not take. Named rather than a
/// 404, because a client that guessed the method is not a client at the wrong
/// address.
fn wrong_method(path: &str, methods: &'static str) -> Answer {
    allowing(
        refuse(None, 405, format!("{path} takes {methods}")),
        methods,
    )
}

/// A 405 with the `Allow` RFC 9110 requires of it, naming what the route takes.
fn allowing(mut answer: Answer, methods: &'static str) -> Answer {
    answer.headers.push(("allow", methods.to_string()));
    answer
}

/// A plain-text answer, which is what every refusal is.
fn plain(status: u16, body: String) -> Answer {
    Answer {
        status,
        content_type: TEXT_PLAIN,
        body: AnswerBody::Bytes(body.into_bytes().into()),
        headers: Vec::new(),
    }
}

/// Every refusal is logged: the reason text is the only record of why a
/// pool's uploads are not landing.
pub fn refuse(signer: Option<PoolId>, status: u16, reason: String) -> Answer {
    refuse_withholding(signer, status, reason, None)
}

/// A refusal whose log line carries more than its body: `withheld` is appended
/// to what is logged and never sent.
fn refuse_withholding(
    signer: Option<PoolId>,
    status: u16,
    reason: String,
    withheld: Option<String>,
) -> Answer {
    let severity = if status >= 500 { ERR } else { WARNING };
    let logged = match &withheld {
        Some(withheld) => format!("{reason}: {withheld}"),
        None => reason.clone(),
    };
    eprintln!("{severity}refused {}: {status}, {logged}", named(signer));
    plain(status, reason)
}

/// How a request is named before anything it claims has been verified.
pub fn named(signer: Option<PoolId>) -> String {
    match signer {
        Some(pool_id) => pool_id.to_bech32(),
        None => "an unidentified client".to_string(),
    }
}
