use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use futures_util::StreamExt;
use petrel_proto::{Event, EventBody, Failure, FeatureState, Hello, Info, Reached};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::*;
use crate::act::Hands;
use crate::chatdb::fixture::{DM, Fixture, Said, now as millis};
use crate::config::Paths;
use crate::driver::Driver;
use crate::journal::Journal;
use crate::webhooks::Courier;

/// The real driver would work the Messages of whoever runs the tests.
struct Nothing;

impl Driver for Nothing {
    fn features(&mut self) -> Vec<FeatureState> {
        Vec::new()
    }

    fn perform(&mut self, _: &Action) -> Result<()> {
        unreachable!("no feature is on")
    }
}

/// Busy the first time it is asked.
struct Slow(Arc<AtomicU32>);

impl Driver for Slow {
    fn features(&mut self) -> Vec<FeatureState> {
        vec![FeatureState { feature: Feature::MarkRead, available: true, reason: None }]
    }

    fn perform(&mut self, _: &Action) -> Result<()> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 { Err(Refusal::new(ErrorCode::Busy, "in use")) } else { Ok(()) }
    }
}

/// The whole server without its TLS, on a database of made up messages.
struct Server {
    fixture: Fixture,
    app: Arc<App>,
    address: String,
    client: reqwest::Client,
}

impl Server {
    async fn new() -> Self {
        Self::with_webhook_hosts(Vec::new()).await
    }

    async fn with_webhook_hosts(named: Vec<String>) -> Self {
        Self::with(named, Hands::new(|| Nothing).unwrap()).await
    }

    async fn with(named: Vec<String>, hands: Hands) -> Self {
        let fixture = Fixture::new();
        let messages = fixture.dir.join("Library/Messages");
        std::fs::create_dir_all(&messages).unwrap();
        std::os::unix::fs::symlink(fixture.dir.join("chat.db"), messages.join("chat.db")).unwrap();
        for n in 1..=5 {
            let guid = format!("M{n}");
            fixture.say(Said { chat: 1, guid: &guid, text: Some("hi"), from: Some(1), date: millis() - 100_000 + n });
        }
        let paths = Paths::at(fixture.dir.clone(), fixture.dir.join("data")).unwrap();
        let journal = Journal::open(&paths.journal()).unwrap();
        let app = App::new(paths, journal, hands, "secret".into(), "27.3".into(), Courier::new(named).unwrap());
        let watching = app.clone();
        std::thread::spawn(move || crate::runner::run(&watching));
        tokio::spawn(crate::outbox::run(app.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let router = router(app.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });
        until(Duration::from_secs(5), || async { Ok(app.journal.watched()?) }).await.unwrap().unwrap();
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        Self { fixture, app, address, client: reqwest::Client::new() }
    }

    fn request(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        let url = format!("http://{}/v1{path}", self.address);
        self.client.request(method.parse().unwrap(), url).bearer_auth("secret")
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> T {
        let answer = self.request("GET", path).send().await.unwrap();
        assert!(answer.status().is_success(), "{path}: {}", answer.status());
        answer.json().await.unwrap()
    }

    async fn refused(&self, method: &str, path: &str, body: serde_json::Value) -> ErrorCode {
        let answer = self.request(method, path).json(&body).send().await.unwrap();
        assert!(!answer.status().is_success(), "{path}");
        answer.json::<Failure>().await.unwrap().error.code
    }

    async fn stream(&self, query: &str) -> (Hello, impl StreamExt<Item = Event> + Unpin + use<>) {
        let mut request = format!("ws://{}/v1/stream{query}", self.address).into_client_request().unwrap();
        request.headers_mut().insert("Authorization", "Bearer secret".parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let Some(Ok(Frame::Text(hello))) = socket.next().await else { panic!("no hello") };
        let events = socket.filter_map(|frame| async {
            match frame {
                Ok(Frame::Text(text)) => Some(serde_json::from_str(&text).unwrap()),
                _ => None,
            }
        });
        (serde_json::from_str(&hello).unwrap(), Box::pin(events))
    }
}

/// The next new message on a stream.
async fn next_message(events: &mut (impl StreamExt<Item = Event> + Unpin)) -> (i64, String) {
    let wait = async {
        while let Some(event) = events.next().await {
            if let EventBody::Message { message, .. } = event.body {
                return (event.seq.unwrap(), message.guid);
            }
        }
        panic!("the stream ended");
    };
    tokio::time::timeout(Duration::from_secs(10), wait).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_told_without_the_token() {
    let server = Server::new().await;
    for (path, token) in [("/v1/info", "wrong"), ("/v1/stream", ""), ("/", "secre")] {
        let url = format!("http://{}{path}", server.address);
        assert_eq!(server.client.get(url).bearer_auth(token).send().await.unwrap().status(), 401);
    }
    let info: Info = server.get("/info").await;
    assert_eq!((info.macos.as_str(), info.account.as_deref()), ("27.3", Some("me@example.com")));
    assert!(info.can(Feature::SendText) && !info.can(Feature::React));
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_and_search() {
    let server = Server::new().await;
    let guids = |messages: &[Message]| messages.iter().map(|m| m.guid.clone()).collect::<Vec<_>>();
    let page: Page = server.get(&format!("/chats/{DM}/messages?limit=2")).await;
    assert_eq!((guids(&page.messages), page.more), (vec!["M5".into(), "M4".into()], true));
    let before = page.messages[1].position();
    let page: Page = server.get(&format!("/chats/{DM}/messages?before={before}")).await;
    assert_eq!((guids(&page.messages), page.more), (vec!["M3".into(), "M2".into(), "M1".into()], false));
    let page: Page = server.get(&format!("/chats/{DM}/messages?around=M3&limit=3")).await;
    assert_eq!(guids(&page.messages), ["M4", "M3", "M2", "M1"]);
    let found: Vec<Message> = server.get("/messages?guids=M1,M4,NONE").await;
    assert_eq!(found.len(), 2);
    let page: Page = server.get(&format!("/search?q=HI&limit=3&chat={},other", DM.replace('+', "%2B"))).await;
    assert_eq!((guids(&page.messages), page.more), (vec!["M5".into(), "M4".into(), "M3".into()], true));
    let before = page.messages[2].position();
    let page: Page = server.get(&format!("/search?q=HI&before={before}&from=%2B15555550100,me")).await;
    assert_eq!((guids(&page.messages), page.more), (vec!["M2".into(), "M1".into()], false));
    let page: Page = server.get("/messages?after_row=2&limit=2").await;
    assert_eq!((guids(&page.messages), page.more), (vec!["M3".into(), "M4".into()], true));
    assert_eq!(server.refused("GET", &format!("/chats/{DM}/messages?before=x"), json!(null)).await, ErrorCode::Invalid);
    assert_eq!(server.refused("GET", "/chats/none", json!(null)).await, ErrorCode::NotFound);
    assert_eq!(server.refused("GET", "/nothing", json!(null)).await, ErrorCode::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_resumes_where_it_was_cut_and_goes_on_live() {
    let server = Server::new().await;
    let say = |guid: &str| {
        server.fixture.say(Said { chat: 1, guid, text: Some("x"), from: Some(1), date: millis() });
    };
    let sync: Sync = server.get("/sync").await;
    let (hello, mut events) = server.stream(&format!("?epoch={}&after={}", sync.epoch, sync.seq)).await;
    assert!(hello.resumed);
    say("LIVE");
    let (seq, guid) = next_message(&mut events).await;
    assert_eq!(guid, "LIVE");
    drop(events);
    say("AWAY1");
    say("AWAY2");
    until(Duration::from_secs(5), || async { Ok((server.app.journal.position()?.1 >= seq + 2).then_some(())) })
        .await
        .unwrap();
    let (hello, mut events) = server.stream(&format!("?epoch={}&after={seq}", sync.epoch)).await;
    assert!(hello.resumed);
    say("BACK");
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(next_message(&mut events).await.1);
    }
    assert_eq!(seen, ["AWAY1", "AWAY2", "BACK"]);
    server.app.set_mute(Some("no permission".into()));
    let told = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EventBody::Features { features } = events.next().await.unwrap().body {
                return features;
            }
        }
    });
    assert!(told.await.unwrap().iter().any(|state| state.feature == Feature::SendText && !state.available));
    server.app.journal.start_over().unwrap();
    let end = async { while events.next().await.is_some() {} };
    tokio::time::timeout(Duration::from_secs(5), end).await.expect("the stream goes on");
    for query in ["", "?epoch=other&after=1", &format!("?epoch={}&after=99999", sync.epoch)] {
        assert!(!server.stream(query).await.0.resumed, "{query}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sends_are_checked_and_answered_once() {
    let server = Server::new().await;
    let path = format!("/chats/{DM}/messages");
    assert_eq!(server.refused("POST", &path, json!({"id": "a", "text": " "})).await, ErrorCode::Invalid);
    assert_eq!(server.refused("POST", &path, json!({"id": "../a", "text": "x"})).await, ErrorCode::Invalid);
    assert_eq!(
        server.refused("POST", &path, json!({"id": "a", "upload": "u", "name": "x.png"})).await,
        ErrorCode::NotFound
    );
    let reply = json!({"id": "a", "text": "x", "reply_to": {"message": "M1"}});
    assert_eq!(server.refused("POST", &path, reply).await, ErrorCode::Unavailable);
    // Tests send nothing.
    for _ in 0..2 {
        let answer = server.request("POST", &path).json(&json!({"id": "a", "text": "x"})).send().await.unwrap();
        let send: Send = answer.json().await.unwrap();
        assert!(matches!(send.state, SendState::Failed { reached: Reached::No, .. }), "{send:?}");
    }
    assert_eq!(server.refused("POST", &path, json!({"id": "a", "text": "y"})).await, ErrorCode::Conflict);
    // An id that is known does not let through what is never valid.
    for upload in ["../token", "/etc/hosts"] {
        let message = json!({"id": "a", "upload": upload, "name": "x.png"});
        assert_eq!(server.refused("POST", &path, message).await, ErrorCode::NotFound);
    }
    let message = json!({"id": "a", "upload": "u", "name": "../x.png"});
    assert_eq!(server.refused("POST", &path, message).await, ErrorCode::Invalid);
    let past = json!({"id": "s", "chat": DM, "text": "x", "at": 5});
    assert_eq!(server.refused("POST", "/scheduled", past).await, ErrorCode::Invalid);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_go_both_ways() {
    let server = Server::new().await;
    server.fixture.attach(1, "FILE", "notes.html", "text/html", Some(b"0123456789"));
    let answer = server.request("GET", "/attachments/FILE").header("Range", "bytes=2-4").send().await.unwrap();
    assert_eq!(answer.status(), 206);
    assert_eq!(answer.headers()["content-type"], "text/html");
    assert_eq!(answer.headers()["content-security-policy"], "default-src 'none'; sandbox");
    assert_eq!(answer.text().await.unwrap(), "234");
    let answer = server.request("PUT", "/uploads/u1").body("contents").send().await.unwrap();
    assert_eq!(answer.status(), 204);
    let stored =
        std::fs::read_dir(server.app.paths.uploads()).unwrap().flatten().map(|f| f.file_name()).collect::<Vec<_>>();
    assert_eq!(stored, ["u1"]);
    assert_eq!(server.refused("PUT", "/uploads/a%2Fb", json!(null)).await, ErrorCode::Invalid);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_webhook_gets_signed_events_in_order_and_again_after_an_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let place = listener.local_addr().unwrap().to_string();
    let server = Server::with_webhook_hosts(vec![place.clone()]).await;
    let url = format!("http://{place}/hook");
    let (seen, mut hooks) = tokio::sync::mpsc::unbounded_channel();
    let handler = post(move |headers: HeaderMap, body: String| async move {
        let first = !body.contains("SECOND") && !headers.contains_key("never");
        seen.send((headers["petrel-signature"].to_str().unwrap().to_owned(), body)).unwrap();
        static TIMES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let times = TIMES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if first && times == 0 { StatusCode::BAD_GATEWAY } else { StatusCode::OK }
    });
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/hook", handler)).await });
    let body = json!({"url": url, "events": ["message"]});
    let created: WebhookCreated =
        server.request("POST", "/webhooks").json(&body).send().await.unwrap().json().await.unwrap();
    tokio::spawn(crate::webhooks::run(server.app.clone()));
    for guid in ["FIRST", "SECOND"] {
        server.fixture.say(Said { chat: 1, guid, text: Some("x"), from: Some(1), date: millis() });
    }
    for guid in ["FIRST", "FIRST", "SECOND"] {
        let (signature, body) = tokio::time::timeout(Duration::from_secs(10), hooks.recv()).await.unwrap().unwrap();
        assert!(body.contains(guid), "{guid} in {body}");
        assert_eq!(signature, format!("sha256={}", crate::webhooks::sign(&created.secret, body.as_bytes())));
    }
}

#[tokio::test]
async fn a_webhook_cannot_reach_the_other_services_of_the_mac() {
    let server = Server::new().await;
    for url in ["http://127.0.0.1:3773/", "http://localhost:3773/", "file:///etc/passwd"] {
        let body = serde_json::json!({"url": url, "events": []});
        assert_eq!(server.refused("POST", "/webhooks", body).await, ErrorCode::Invalid, "{url}");
    }
}

#[tokio::test]
async fn a_slow_webhook_holds_up_no_other() {
    let (mut places, mut arrivals) = (Vec::new(), Vec::new());
    for pause in [3000, 0] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        places.push(listener.local_addr().unwrap().to_string());
        let (seen, hooks) = tokio::sync::mpsc::unbounded_channel();
        arrivals.push(hooks);
        let handler = post(move |body: String| async move {
            tokio::time::sleep(Duration::from_millis(pause)).await;
            let _ = seen.send(body);
        });
        tokio::spawn(async move { axum::serve(listener, Router::new().route("/", handler)).await });
    }
    let server = Server::with_webhook_hosts(places.clone()).await;
    for place in &places {
        let body = serde_json::json!({"url": format!("http://{place}/"), "events": ["contacts"]});
        assert!(server.request("POST", "/webhooks").json(&body).send().await.unwrap().status().is_success());
    }
    tokio::spawn(crate::webhooks::run(server.app.clone()));
    for _ in 0..3 {
        server.app.journal.publish(EventBody::Contacts).unwrap();
    }
    for _ in 0..3 {
        tokio::time::timeout(Duration::from_secs(2), arrivals[1].recv()).await.unwrap().unwrap();
    }
    assert!(arrivals[0].try_recv().is_err());
}

#[tokio::test]
async fn a_repeated_send_gets_its_answer_also_when_sending_is_off_by_now() {
    let server = Server::new().await;
    let message = NewMessage { id: "a".into(), text: Some("x".into()), ..NewMessage::default() };
    server.app.journal.accept("a", &Order::Chat { chat: DM.into(), message: message.clone() }).unwrap();
    server.app.journal.close("a").unwrap();
    server.app.set_mute(Some("no permission".into()));
    let answer = server.request("POST", &format!("/chats/{DM}/messages")).json(&message).send().await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let send: Send = answer.json().await.unwrap();
    assert!(matches!(send.state, SendState::Failed { reached: Reached::No, .. }));
    let other = NewMessage { id: "b".into(), ..message };
    let answer = server.request("POST", &format!("/chats/{DM}/messages")).json(&other).send().await.unwrap();
    assert_eq!(answer.status(), StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test(flavor = "multi_thread")]
async fn locations_are_served_and_told() {
    let server = Server::new().await;
    // Nothing is known of Find My yet.
    assert_eq!(server.refused("GET", "/locations", json!(null)).await, ErrorCode::Unavailable);
    server.app.find_my.set_reason(Some("allow it".into()));
    assert_eq!(server.refused("GET", "/locations", json!(null)).await, ErrorCode::Unavailable);
    server.app.find_my.set_reason(None);
    assert!(server.get::<Info>("/info").await.can(Feature::FindMy));
    assert_eq!(server.get::<Locations>("/locations").await, Locations::default());

    let (_, mut events) = server.stream("").await;
    let point = petrel_proto::Point { latitude: 28.1, longitude: -15.4, accuracy: 100.0 };
    let ana = crate::findmy::Person {
        name: "Ana".into(),
        place: Some("Calle Inventada, 12".into()),
        at: Some(1),
        point: Some(point),
    };
    server.app.set_people(vec![ana]);
    let told = async {
        while let Some(event) = events.next().await {
            if let EventBody::Locations { locations } = event.body {
                assert_eq!(event.seq, None);
                return locations;
            }
        }
        panic!("the stream ended");
    };
    let told = tokio::time::timeout(Duration::from_secs(10), told).await.unwrap();
    assert_eq!((told.people.len(), told.people[0].point), (1, Some(point)));
    assert_eq!(server.get::<Locations>("/locations").await, told);
    let map = "/map?latitude=99&longitude=0&width=300&height=160&span=800";
    assert_eq!(server.refused("GET", map, json!(null)).await, ErrorCode::Invalid);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_the_mac_was_too_busy_for_is_done_later() {
    let asked = Arc::new(AtomicU32::new(0));
    let counted = asked.clone();
    let server = Server::with(Vec::new(), Hands::new(move || Slow(counted.clone())).unwrap()).await;
    let waiting = || server.app.journal.wanted_reads().unwrap().len();

    let answer = server.request("POST", &format!("/chats/{DM}/read")).json(&json!({"read": true})).send().await;
    let answer = answer.unwrap();
    assert_eq!(answer.status(), 202);
    assert!(answer.json::<Chat>().await.unwrap().unread > 0);
    assert_eq!(waiting(), 1);
    crate::reads::go_round(&server.app).await.unwrap();
    assert_eq!((asked.load(Ordering::SeqCst), waiting()), (2, 0));

    // Nobody saw what came after the reader looked.
    server.app.journal.want_read(DM, 0).unwrap();
    crate::reads::go_round(&server.app).await.unwrap();
    assert_eq!((asked.load(Ordering::SeqCst), waiting()), (2, 0));
}
