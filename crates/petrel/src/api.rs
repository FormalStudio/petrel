//! The routes of `docs/spec.md`.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Router, http::HeaderValue};
use futures_util::StreamExt;
use petrel_proto::{
    Chat, Contact, Edit, ErrorCode, ErrorInfo, Failure, Feature, Info, Locations, MarkRead, Member, Message, NewChat,
    NewMessage, NewWebhook, Page, Position, React, ReactionKind, Rename, Scheduled, Send, SendState, Sync, Typing,
    Unsend, Webhook, WebhookCreated,
};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use tokio::io::AsyncWriteExt;
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeFile;

use crate::app::{App, Result, until};
use crate::chatdb::{ChatDb, PAGE, Search};
use crate::doors::Visitor;
use crate::driver::{Action, Refusal};
use crate::journal::{Accepted, Order, now};
use crate::maps;
use crate::media::{self, Form};
use crate::outbox::{is_file_name, is_id};
use crate::stream;

/// iMessage itself takes 100 MB.
const UPLOAD_LIMIT: usize = 250_000_000;
/// How long a send is waited for before the answer is its state so far.
const SEND_WAIT: Duration = Duration::from_secs(30);
/// How long Messages may take to write down what the driver did.
const ACT_WAIT: Duration = Duration::from_secs(10);

type Shared = State<Arc<App>>;

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let status = match self.code {
            ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorCode::Invalid => StatusCode::BAD_REQUEST,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::Conflict | ErrorCode::Ambiguous => StatusCode::CONFLICT,
            ErrorCode::Unavailable => StatusCode::NOT_IMPLEMENTED,
            ErrorCode::Busy => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Failed => StatusCode::BAD_GATEWAY,
            ErrorCode::Internal | ErrorCode::Unknown => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let failure = Failure { error: ErrorInfo { code: self.code, message: self.message } };
        (status, axum::Json(failure)).into_response()
    }
}

fn invalid(why: impl Into<String>) -> Refusal {
    Refusal::new(ErrorCode::Invalid, why)
}

fn missing(what: &str) -> Refusal {
    Refusal::new(ErrorCode::NotFound, format!("there is no such {what}"))
}

impl From<JsonRejection> for Refusal {
    fn from(rejection: JsonRejection) -> Self {
        invalid(rejection.body_text())
    }
}

impl From<QueryRejection> for Refusal {
    fn from(rejection: QueryRejection) -> Self {
        invalid(rejection.body_text())
    }
}

/// The ones of axum, with errors in the form of this API.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(Refusal))]
struct Json<T>(T);

impl<T: serde::Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(Refusal))]
struct Query<T>(T);

pub fn router(app: Arc<App>) -> Router {
    let v1 = Router::new()
        .route("/info", get(info))
        .route("/sync", get(sync))
        .route("/chats", post(new_chat))
        .route("/chats/{chat}", get(chat).delete(delete_chat))
        .route("/chats/{chat}/name", put(rename))
        .route("/chats/{chat}/messages", get(messages).post(send))
        .route("/chats/{chat}/read", post(mark_read))
        .route("/chats/{chat}/typing", post(typing))
        .route("/chats/{chat}/members", post(add_member))
        .route("/chats/{chat}/members/{address}", delete(remove_member))
        .route("/chats/{chat}/leave", post(leave))
        .route("/messages", get(some_messages))
        .route("/messages/{message}", get(message))
        .route("/messages/{message}/reaction", post(react))
        .route("/messages/{message}/edit", post(edit))
        .route("/messages/{message}/unsend", post(unsend))
        .route("/messages/{message}/notify", post(notify))
        .route("/search", get(search))
        .route("/contacts", get(contacts))
        .route("/contacts/{contact}/photo", get(photo))
        .route("/locations", get(locations))
        .route("/sends/{id}", get(sent).delete(give_up))
        .route("/scheduled", get(scheduled).post(schedule))
        .route("/scheduled/{id}", delete(unschedule))
        .route("/webhooks", get(webhooks).post(add_webhook))
        .route("/webhooks/{id}", delete(remove_webhook))
        .layer(CompressionLayer::new())
        // These are files or a stream, and are not compressed.
        .route("/attachments/{attachment}", get(attachment))
        .route("/map", get(map))
        .route("/uploads/{id}", put(upload).layer(DefaultBodyLimit::disable()))
        .route("/stream", get(stream::open));
    Router::new()
        .nest("/v1", v1)
        .fallback(|| async { missing("route") })
        .layer(middleware::from_fn_with_state(app.clone(), authorize))
        .with_state(app)
}

async fn authorize(State(app): Shared, request: Request, next: Next) -> Response {
    let given = request.headers().get(header::AUTHORIZATION).and_then(|value| value.to_str().ok());
    let given = given.and_then(|value| value.strip_prefix("Bearer ")).unwrap_or_default();
    if !bool::from(given.as_bytes().ct_eq(app.token.as_bytes())) {
        return Refusal::new(ErrorCode::Unauthorized, "the token is missing or wrong").into_response();
    }
    if let Some(visitor) = request.extensions().get::<Visitor>() {
        visitor.is_known();
    }
    let mut response = next.run(request).await;
    // Attachments come from other people, and must never run as a page of this server.
    let headers = response.headers_mut();
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; sandbox"));
    response
}

// Reading

async fn info(State(app): Shared) -> Result<Json<Info>> {
    Ok(Json(app.info().await?))
}

async fn sync(State(app): Shared) -> Result<Json<Sync>> {
    // The number first: what changes while the chats are read comes again as an event.
    let (epoch, seq) = app.journal.position()?;
    let chats = app.read(ChatDb::chats).await?;
    Ok(Json(Sync { epoch, seq, chats }))
}

async fn find_chat(app: &Arc<App>, guid: String) -> Result<Chat> {
    app.read(move |db| db.chat(&guid)).await?.ok_or_else(|| missing("chat"))
}

async fn find_message(app: &Arc<App>, guid: String) -> Result<Message> {
    app.read(move |db| db.message(&guid)).await?.ok_or_else(|| missing("message"))
}

async fn chat(State(app): Shared, Path(guid): Path<String>) -> Result<Json<Chat>> {
    Ok(Json(find_chat(&app, guid).await?))
}

async fn message(State(app): Shared, Path(guid): Path<String>) -> Result<Json<Message>> {
    Ok(Json(find_message(&app, guid).await?))
}

#[derive(Deserialize)]
struct PageQuery {
    before: Option<String>,
    after: Option<String>,
    around: Option<String>,
    limit: Option<u32>,
}

fn position(text: &str) -> Result<Position> {
    text.parse().map_err(invalid)
}

async fn messages(State(app): Shared, Path(chat): Path<String>, Query(query): Query<PageQuery>) -> Result<Json<Page>> {
    let limit = query.limit.unwrap_or(50).clamp(1, PAGE);
    let page = match (query.before, query.after, query.around) {
        (before, None, None) => {
            let before = before.as_deref().map(position).transpose()?;
            app.read(move |db| db.before(&chat, before, limit)).await?
        }
        (None, Some(after), None) => {
            let after = position(&after)?;
            app.read(move |db| db.after(&chat, after, limit)).await?
        }
        (None, None, Some(guid)) => {
            let found = app.read(move |db| {
                let Some(middle) = db.message(&guid)?.filter(|message| message.chat == chat) else { return Ok(None) };
                let mut newer = db.after(&chat, middle.position(), limit / 2)?.messages;
                let older = db.before(&chat, Some(middle.position()), limit - limit / 2)?;
                newer.push(middle);
                newer.extend(older.messages);
                Ok(Some(Page { messages: newer, more: older.more }))
            });
            found.await?.ok_or_else(|| missing("message in this chat"))?
        }
        _ => return Err(invalid("before, after and around exclude each other")),
    };
    Ok(Json(page))
}

#[derive(Deserialize)]
struct Which {
    guids: Option<String>,
    after_row: Option<i64>,
    limit: Option<u32>,
}

fn several(list: Option<String>) -> Result<Vec<String>> {
    let list: Vec<String> =
        list.iter().flat_map(|list| list.split(',')).filter(|value| !value.is_empty()).map(str::to_owned).collect();
    if list.len() > 200 { Err(invalid("at most 200 values at once")) } else { Ok(list) }
}

async fn some_messages(State(app): Shared, Query(query): Query<Which>) -> Result<Response> {
    let limit = query.limit.unwrap_or(50).clamp(1, PAGE);
    match (query.guids, query.after_row) {
        (Some(guids), None) => {
            let guids = several(Some(guids))?;
            Ok(Json(app.read(move |db| db.messages_by_guid(&guids)).await?).into_response())
        }
        (None, Some(row)) => {
            let settled = app.settled();
            Ok(Json(app.read(move |db| db.after_row(row, settled, limit)).await?).into_response())
        }
        _ => Err(invalid("either guids or after_row")),
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    chat: Option<String>,
    from: Option<String>,
    has: Option<String>,
    since: Option<i64>,
    until: Option<i64>,
    before: Option<String>,
    limit: Option<u32>,
}

async fn search(State(app): Shared, Query(query): Query<SearchQuery>) -> Result<Json<Page>> {
    if query.has.as_deref().is_some_and(|has| !["image", "video", "audio", "file", "link"].contains(&has)) {
        return Err(invalid("has is image, video, audio, file or link"));
    }
    let mut from = several(query.from)?;
    let from_me = from.iter().any(|address| address == "me");
    from.retain(|address| address != "me");
    let search = Search {
        text: query.q,
        chats: several(query.chat)?,
        from,
        from_me,
        has: query.has,
        since: query.since,
        until: query.until,
        before: query.before.as_deref().map(position).transpose()?,
        limit: query.limit.unwrap_or(50).clamp(1, PAGE),
    };
    Ok(Json(app.read(move |db| db.search(&search)).await?))
}

#[derive(Deserialize)]
struct FileQuery {
    #[serde(default, rename = "as")]
    form: Form,
    size: Option<u32>,
}

async fn attachment(
    State(app): Shared,
    Path(guid): Path<String>,
    Query(query): Query<FileQuery>,
    request: Request,
) -> Result<Response> {
    let media::Served { path, mime, whole } = media::file(&app, guid, query.form, query.size).await?;
    let mime = mime.parse().unwrap_or_else(|_| "application/octet-stream".parse().expect("it is a type"));
    let Ok(response) = ServeFile::new_with_mime(path, &mime).try_call(request).await else {
        return Err(Refusal::new(ErrorCode::NotFound, "the file is not on the Mac"));
    };
    let mut response = response.map(Body::new);
    // The file of a guid stays the same once it is there.
    let keep = if whole { "private, max-age=31536000" } else { "no-store" };
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(keep));
    Ok(response)
}

async fn contacts(State(app): Shared, headers: HeaderMap) -> Response {
    let book = app.book();
    let tag = format!("\"{:x}\"", book.tag);
    let known = headers.get(header::IF_NONE_MATCH).is_some_and(|given| given.as_bytes() == tag.as_bytes());
    let tagged = [(header::ETAG, tag)];
    if known {
        (StatusCode::NOT_MODIFIED, tagged).into_response()
    } else {
        (tagged, axum::Json(&book.contacts)).into_response()
    }
}

async fn photo(State(app): Shared, Path(id): Path<String>) -> Result<Response> {
    let book = app.book();
    let contact: Contact =
        book.contacts.iter().find(|contact| contact.id == id).ok_or_else(|| missing("contact"))?.clone();
    let photo = tokio::task::spawn_blocking(move || app.photo(&contact)).await;
    let photo = photo.map_err(|_| Refusal::new(ErrorCode::Internal, "reading stopped halfway"))??;
    let photo = photo.ok_or_else(|| missing("photo"))?;
    let mime = match &photo[..] {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xff, 0xd8, ..] => "image/jpeg",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "image/heic",
        _ => "application/octet-stream",
    };
    Ok(([(header::CONTENT_TYPE, mime)], photo).into_response())
}

async fn locations(State(app): Shared) -> Result<Json<Locations>> {
    // First, so that what stopped it before is tried again.
    app.find_my.ask();
    app.need(Feature::FindMy)?;
    Ok(Json(app.locations()))
}

async fn map(Query(view): Query<maps::View>) -> Result<Response> {
    if !view.is_possible() {
        return Err(invalid("there is no map of that place and size"));
    }
    let picture = maps::draw(view).await?;
    let headers = [(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "private, max-age=86400")];
    Ok((headers, picture).into_response())
}

// Sending

async fn upload(State(app): Shared, Path(id): Path<String>, body: Body) -> Result<StatusCode> {
    if !is_id(&id) {
        return Err(invalid("an id is letters, digits, - and _"));
    }
    let disk = |error: std::io::Error| {
        tracing::error!(%error, "an upload could not be stored");
        Refusal::new(ErrorCode::Internal, "the file could not be stored on the Mac")
    };
    let folder = app.paths.uploads();
    let half = folder.join(format!("{}.half", uuid::Uuid::new_v4()));
    let store = async {
        let mut file = tokio::fs::File::create_new(&half).await.map_err(disk)?;
        let mut body = body.into_data_stream();
        let mut size = 0;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|_| invalid("the upload was cut off"))?;
            size += chunk.len();
            if size > UPLOAD_LIMIT {
                return Err(invalid(format!("the file is larger than {} MB", UPLOAD_LIMIT / 1_000_000)));
            }
            file.write_all(&chunk).await.map_err(disk)?;
        }
        file.flush().await.map_err(disk)?;
        tokio::fs::rename(&half, folder.join(&id)).await.map_err(disk)
    };
    let stored = store.await;
    if stored.is_err() {
        let _ = tokio::fs::remove_file(&half).await;
    }
    stored.map(|()| StatusCode::NO_CONTENT)
}

async fn send(State(app): Shared, Path(chat): Path<String>, Json(message): Json<NewMessage>) -> Result<Response> {
    match (&message.text, &message.upload) {
        (Some(text), None) => check_text(text)?,
        (None, Some(upload)) if !is_id(upload) => return Err(missing("upload")),
        (None, Some(_)) if !message.name.as_deref().is_some_and(is_file_name) => {
            return Err(invalid("the file has no name that can be used"));
        }
        (None, Some(_)) => {}
        _ => return Err(invalid("a message has either text or an upload")),
    }
    // A repeat gets the answer of the first one, whatever has changed since.
    if app.journal.send(&message.id)?.is_none() {
        can_send(&app, &chat, &message).await?;
    }
    let id = message.id.clone();
    accept(&app, &id, Order::Chat { chat, message }).await
}

/// What can be different the next time.
async fn can_send(app: &Arc<App>, chat: &str, message: &NewMessage) -> Result<()> {
    if let Some(upload) = &message.upload {
        app.need(Feature::SendFile)?;
        if message.reply_to.is_some() {
            return Err(Refusal::new(ErrorCode::Unavailable, "a file cannot be sent as a reply"));
        }
        if !app.paths.uploads().join(upload).is_file() {
            return Err(missing("upload"));
        }
    } else {
        app.need(if message.reply_to.is_some() { Feature::Reply } else { Feature::SendText })?;
    }
    find_chat(app, chat.to_owned()).await.map(drop)
}

async fn new_chat(State(app): Shared, Json(new): Json<NewChat>) -> Result<Response> {
    check_text(&new.text)?;
    if new.addresses.is_empty() || new.addresses.len() > 32 || !new.addresses.iter().all(|address| is_address(address))
    {
        return Err(invalid("addresses are phone numbers with their country (+34…) or email addresses"));
    }
    if app.journal.send(&new.id)?.is_none() {
        app.need(if new.addresses.len() > 1 { Feature::GroupMembers } else { Feature::NewChat })?;
    }
    accept(&app, &new.id, Order::New { addresses: new.addresses, text: new.text }).await
}

fn check_text(text: &str) -> Result<()> {
    match text.trim() {
        "" => Err(invalid("the text is empty")),
        _ if text.len() > 100_000 => Err(invalid("the text is too long")),
        _ => Ok(()),
    }
}

fn is_address(address: &str) -> bool {
    let phone = address
        .strip_prefix('+')
        .is_some_and(|digits| (5..=15).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit()));
    let email = address.split_once('@').is_some_and(|(name, host)| {
        let good = |c: char| c.is_ascii_alphanumeric() || ".-_+%'".contains(c);
        !name.is_empty() && host.contains('.') && address.len() < 255 && name.chars().chain(host.chars()).all(good)
    });
    phone || email
}

/// Queues it, and answers when it was sent, failed, or took long.
async fn accept(app: &Arc<App>, id: &str, order: Order) -> Result<Response> {
    if !is_id(id) {
        return Err(invalid("an id is letters, digits, - and _"));
    }
    let mut frames = app.journal.subscribe();
    match app.journal.accept(id, &order)? {
        Accepted::Conflict => return Err(Refusal::new(ErrorCode::Conflict, "this id was used for another message")),
        Accepted::New => app.outbox.notify_one(),
        Accepted::Repeated(_) => {}
    }
    let end = tokio::time::Instant::now() + SEND_WAIT;
    loop {
        let send = app.journal.send(id)?.ok_or_else(|| missing("send"))?;
        if matches!(send.state, SendState::Sent { .. } | SendState::Failed { .. }) {
            return Ok(Json(send).into_response());
        }
        loop {
            match tokio::time::timeout_at(end, frames.recv()).await {
                Err(_) => return Ok((StatusCode::ACCEPTED, Json(send)).into_response()),
                Ok(Ok(frame)) if frame.name != "send" => {}
                Ok(_) => break,
            }
        }
    }
}

async fn sent(State(app): Shared, Path(id): Path<String>) -> Result<Json<Send>> {
    Ok(Json(app.journal.send(&id)?.ok_or_else(|| missing("send"))?))
}

/// For a client whose request got no answer: after this it knows, and nothing is sent that was not yet.
async fn give_up(State(app): Shared, Path(id): Path<String>) -> Result<Json<Send>> {
    if !is_id(&id) {
        return Err(invalid("an id is letters, digits, - and _"));
    }
    Ok(Json(app.journal.close(&id)?))
}

async fn scheduled(State(app): Shared) -> Result<Json<Vec<Scheduled>>> {
    Ok(Json(app.journal.scheduled()?))
}

async fn schedule(State(app): Shared, Json(entry): Json<Scheduled>) -> Result<Json<Scheduled>> {
    check_text(&entry.text)?;
    if !is_id(&entry.id) {
        return Err(invalid("an id is letters, digits, - and _"));
    }
    if entry.at <= now() {
        return Err(invalid("that time has passed"));
    }
    app.need(Feature::Schedule)?;
    find_chat(&app, entry.chat.clone()).await?;
    if !app.journal.schedule(&entry)? {
        return Err(Refusal::new(ErrorCode::Conflict, "a message with this id was sent already"));
    }
    Ok(Json(entry))
}

async fn unschedule(State(app): Shared, Path(id): Path<String>) -> Result<StatusCode> {
    if app.journal.unschedule(&id)? { Ok(StatusCode::NO_CONTENT) } else { Err(missing("scheduled message")) }
}

// Through the driver

/// Does it, and waits until `done` sees the result in the database.
async fn act<T, F>(app: &Arc<App>, action: Action, done: F) -> Result<T>
where
    T: std::marker::Send + 'static,
    F: Fn(&ChatDb) -> rusqlite::Result<Option<T>> + Clone + std::marker::Send + 'static,
{
    let trouble = match app.hands.perform(action).await {
        Ok(()) => Refusal::new(ErrorCode::Failed, "Messages has not confirmed it, and may still do it"),
        Err(refusal) if refusal.acted => refusal,
        Err(refusal) => return Err(refusal),
    };
    until(ACT_WAIT, || app.read(done.clone())).await?.ok_or(trouble)
}

async fn react(State(app): Shared, Path(guid): Path<String>, Json(react): Json<React>) -> Result<Json<Message>> {
    match (react.kind, react.emoji.as_deref()) {
        (ReactionKind::Sticker, _) => return Err(invalid("a sticker is not a reaction that can be sent")),
        (ReactionKind::Emoji, None | Some("")) => return Err(invalid("which emoji?")),
        (ReactionKind::Emoji, Some(emoji)) if emoji.len() > 64 => return Err(invalid("that is not one emoji")),
        (ReactionKind::Emoji, _) => app.need(Feature::ReactEmoji)?,
        _ => app.need(Feature::React)?,
    }
    let message = find_message(&app, guid.clone()).await?;
    let React { kind, emoji, part, on } = react;
    let wanted = emoji.clone();
    let is_done = move |message: &Message| {
        let mine = |reaction: &petrel_proto::Reaction| {
            reaction.from_me
                && reaction.part == part
                && reaction.kind == kind
                && (kind != ReactionKind::Emoji || reaction.emoji == wanted)
        };
        message.reactions.iter().any(mine) == on
    };
    if is_done(&message) {
        return Ok(Json(message));
    }
    let action = Action::React { message, part, kind, emoji, on };
    Ok(Json(act(&app, action, move |db| Ok(db.message(&guid)?.filter(&is_done))).await?))
}

/// The owner's own message, for what only its sender can do.
async fn own_message(app: &Arc<App>, guid: String) -> Result<Message> {
    let message = find_message(app, guid).await?;
    if message.from_me { Ok(message) } else { Err(invalid("somebody else sent this message")) }
}

async fn edit(State(app): Shared, Path(guid): Path<String>, Json(edit): Json<Edit>) -> Result<Json<Message>> {
    app.need(Feature::Edit)?;
    check_text(&edit.text)?;
    let message = own_message(&app, guid.clone()).await?;
    let before = message.edited_at;
    let action = Action::Edit { message, part: edit.part, text: edit.text };
    Ok(Json(act(&app, action, move |db| Ok(db.message(&guid)?.filter(|now| now.edited_at != before))).await?))
}

async fn unsend(State(app): Shared, Path(guid): Path<String>, Json(unsend): Json<Unsend>) -> Result<Json<Message>> {
    app.need(Feature::Unsend)?;
    let message = own_message(&app, guid.clone()).await?;
    let part = unsend.part;
    let is_gone = move |message: &Message| {
        message.parts.iter().any(|p| matches!(p, petrel_proto::Part::Unsent { index } if *index == part))
    };
    if is_gone(&message) {
        return Ok(Json(message));
    }
    let action = Action::Unsend { message, part };
    Ok(Json(act(&app, action, move |db| Ok(db.message(&guid)?.filter(is_gone))).await?))
}

async fn notify(State(app): Shared, Path(guid): Path<String>) -> Result<Json<Message>> {
    app.need(Feature::Notify)?;
    let message = own_message(&app, guid.clone()).await?;
    if message.notified {
        return Ok(Json(message));
    }
    if !message.delivered_quietly {
        return Err(invalid("this message was not delivered quietly"));
    }
    let action = Action::Notify { message };
    Ok(Json(act(&app, action, move |db| Ok(db.message(&guid)?.filter(|message| message.notified))).await?))
}

async fn mark_read(
    State(app): Shared,
    Path(guid): Path<String>,
    Json(MarkRead { read }): Json<MarkRead>,
) -> Result<(StatusCode, Json<Chat>)> {
    app.need(if read { Feature::MarkRead } else { Feature::MarkUnread })?;
    let chat = find_chat(&app, guid).await?;
    let guid = chat.guid.clone();
    app.journal.forget_read(&guid, None)?;
    if read && chat.unread == 0 {
        return Ok((StatusCode::OK, Json(chat)));
    }
    let (waiting, sought) = (chat.clone(), guid.clone());
    let action = Action::MarkRead { chat, read };
    match act(&app, action, move |db| Ok(db.chat(&sought)?.filter(|chat| (chat.unread == 0) == read))).await {
        // The client has no later moment to ask again: the person read it now.
        Err(refusal) if read && refusal.code == ErrorCode::Busy && !refusal.acted => {
            let until = waiting.last_message.as_ref().map_or(0, |last| last.date);
            app.journal.want_read(&guid, until)?;
            Ok((StatusCode::ACCEPTED, Json(waiting)))
        }
        done => Ok((StatusCode::OK, Json(done?))),
    }
}

async fn typing(State(app): Shared, Path(guid): Path<String>, Json(typing): Json<Typing>) -> Result<StatusCode> {
    app.need(Feature::Typing)?;
    let chat = find_chat(&app, guid).await?;
    app.hands.perform(Action::Typing { chat, typing: typing.typing }).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn group(app: &Arc<App>, guid: String) -> Result<Chat> {
    let chat = find_chat(app, guid).await?;
    if chat.is_group { Ok(chat) } else { Err(invalid("this chat is not a group")) }
}

async fn rename(
    State(app): Shared,
    Path(guid): Path<String>,
    Json(Rename { name }): Json<Rename>,
) -> Result<Json<Chat>> {
    app.need(Feature::GroupName)?;
    let name = name.trim().to_owned();
    if name.len() > 200 || name.contains(char::is_control) {
        return Err(invalid("that name cannot be used"));
    }
    let chat = group(&app, guid.clone()).await?;
    let is_done = {
        let name = name.clone();
        move |chat: &Chat| chat.name.as_deref().unwrap_or_default() == name
    };
    if is_done(&chat) {
        return Ok(Json(chat));
    }
    let action = Action::Rename { chat, name };
    Ok(Json(act(&app, action, move |db| Ok(db.chat(&guid)?.filter(&is_done))).await?))
}

async fn change_member(app: &Arc<App>, guid: String, address: String, there: bool) -> Result<Json<Chat>> {
    app.need(Feature::GroupMembers)?;
    if !is_address(&address) {
        return Err(invalid("an address is a phone number with its country (+34…) or an email address"));
    }
    let chat = group(app, guid.clone()).await?;
    let is_done = {
        let address = address.clone();
        move |chat: &Chat| chat.members.contains(&address) == there
    };
    if is_done(&chat) {
        return Ok(Json(chat));
    }
    let action = if there { Action::AddMember { chat, address } } else { Action::RemoveMember { chat, address } };
    Ok(Json(act(app, action, move |db| Ok(db.chat(&guid)?.filter(&is_done))).await?))
}

async fn add_member(State(app): Shared, Path(guid): Path<String>, Json(member): Json<Member>) -> Result<Json<Chat>> {
    change_member(&app, guid, member.address, true).await
}

async fn remove_member(State(app): Shared, Path((guid, address)): Path<(String, String)>) -> Result<Json<Chat>> {
    change_member(&app, guid, address, false).await
}

async fn leave(State(app): Shared, Path(guid): Path<String>) -> Result<StatusCode> {
    app.need(Feature::LeaveGroup)?;
    let chat = group(&app, guid.clone()).await?;
    let row = app.read(ChatDb::last_row).await?;
    // Leaving is a line in the conversation.
    act(&app, Action::Leave { chat }, move |db| {
        let left = |message: &Message| message.from_me && message.event == Some(petrel_proto::GroupEvent::Left);
        Ok(db.before(&guid, None, 10)?.messages.iter().any(|message| message.row > row && left(message)).then_some(()))
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_chat(State(app): Shared, Path(guid): Path<String>) -> Result<StatusCode> {
    app.need(Feature::DeleteChat)?;
    let chat = find_chat(&app, guid.clone()).await?;
    act(&app, Action::Delete { chat }, move |db| {
        Ok(db.chat(&guid)?.is_none_or(|chat| chat.last_message.is_none()).then_some(()))
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// Webhooks

async fn webhooks(State(app): Shared) -> Result<Json<Vec<Webhook>>> {
    Ok(Json(app.journal.webhooks()?.into_iter().map(|hook| hook.webhook).collect()))
}

async fn add_webhook(State(app): Shared, Json(new): Json<NewWebhook>) -> Result<(StatusCode, Json<WebhookCreated>)> {
    let url: reqwest::Url = new.url.parse().map_err(|_| invalid("that is not a URL"))?;
    if !["http", "https"].contains(&url.scheme()) {
        return Err(invalid("a webhook is an http or https URL"));
    }
    if app.courier.refuses(&url).await {
        return Err(invalid(
            "a webhook in the local network has to be named in webhook_hosts in config.toml on the Mac",
        ));
    }
    let webhook = Webhook { id: uuid::Uuid::new_v4().to_string(), url: url.into(), events: new.events };
    let secret = crate::config::random_secret();
    app.journal.add_webhook(&webhook, &secret)?;
    Ok((StatusCode::CREATED, Json(WebhookCreated { webhook, secret })))
}

async fn remove_webhook(State(app): Shared, Path(id): Path<String>) -> Result<StatusCode> {
    if app.journal.remove_webhook(&id)? { Ok(StatusCode::NO_CONTENT) } else { Err(missing("webhook")) }
}

#[cfg(test)]
mod tests;
