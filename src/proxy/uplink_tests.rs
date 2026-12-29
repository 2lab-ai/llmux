use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

use reqwest::Response;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::*;

const MB: usize = 1 << 20;

fn post(size: usize) -> ProviderRequest {
    ProviderRequest {
        method: Method::POST,
        path: "/v1/messages".into(),
        headers: http::HeaderMap::new(),
        body: Bytes::from(vec![b'x'; size]),
    }
}

/// HTTP/2 without TLS, so that the server decides when a piece may leave, as
/// Anthropic's does.
fn uplinks(silence: Duration) -> Uplinks {
    let client = reqwest::Client::builder().http2_prior_knowledge();
    Uplinks::new(client, silence).expect("client")
}

async fn send(uplinks: &Uplinks, endpoint: &str, size: usize) -> Result<Response, SendError> {
    let request = post(size);
    uplinks
        .send(endpoint, &request, Priority::First, &mut None)
        .await
}

/// Send `count` requests of `size` bytes at the same time.
fn send_all(
    uplinks: &Arc<Uplinks>,
    endpoint: &str,
    count: usize,
    size: usize,
) -> Vec<JoinHandle<Result<Response, SendError>>> {
    let one = || {
        let (uplinks, endpoint) = (Arc::clone(uplinks), endpoint.to_string());
        tokio::spawn(async move { send(&uplinks, &endpoint, size).await })
    };
    std::iter::repeat_with(one).take(count).collect()
}

/// How many requests are on the line, and how many wait.
fn counts(uplinks: &Uplinks, endpoint: &str) -> (usize, usize) {
    let lines = lock(&uplinks.lines);
    let Some(line) = lines.get(endpoint) else {
        return (0, 0);
    };
    let state = lock(&line.0);
    (state.going.len(), state.waiting.len())
}

/// Wait until [`counts`] is `expected`: other tasks do the work.
async fn until(uplinks: &Uplinks, endpoint: &str, expected: (usize, usize)) {
    let started = Instant::now();
    while counts(uplinks, endpoint) != expected {
        let now = counts(uplinks, endpoint);
        assert!(started.elapsed() < Duration::from_secs(30), "{now:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The text of the error that a request of `size` bytes ends with.
async fn failure(uplinks: &Uplinks, endpoint: &str, size: usize) -> String {
    let result = send(uplinks, endpoint, size).await;
    result.expect_err("an error").to_string()
}

async fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address: SocketAddr = listener.local_addr().expect("address");
    (listener, format!("http://{address}"))
}

type Request = http::Request<h2::RecvStream>;
type Respond = h2::server::SendResponse<Bytes>;

/// 64 KB for each request and no limit for all of them, as Anthropic's server.
async fn handshake(
    tcp: TcpStream,
    one_at_a_time: bool,
) -> h2::server::Connection<TcpStream, Bytes> {
    let mut server = h2::server::Builder::new();
    server.initial_connection_window_size((1 << 31) - 1);
    if one_at_a_time {
        server.max_concurrent_streams(1);
    }
    server.handshake(tcp).await.expect("handshake")
}

/// Serve every request of every connection with `answer`.
fn serve<F>(listener: TcpListener, answer: impl Fn(Request, Respond) -> F + Send + Sync + 'static)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    serve_with(listener, false, answer);
}

fn serve_with<F>(
    listener: TcpListener,
    one_at_a_time: bool,
    answer: impl Fn(Request, Respond) -> F + Send + Sync + 'static,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let answer = Arc::clone(&answer);
            tokio::spawn(async move {
                let mut connection = handshake(tcp, one_at_a_time).await;
                while let Some(Ok((request, respond))) = connection.accept().await {
                    tokio::spawn(answer(request, respond));
                }
            });
        }
    });
}

/// Read a request and confirm 16 KB of it per `every`. Returns the size, or
/// `None` when the client gave up.
async fn read(request: Request, every: Duration) -> Option<usize> {
    let mut body = request.into_body();
    let mut size = 0;
    while let Some(data) = body.data().await {
        let data = data.ok()?;
        size += data.len();
        tokio::time::sleep(every.mul_f64(data.len() as f64 / PIECE as f64)).await;
        body.flow_control().release_capacity(data.len()).ok()?;
    }
    Some(size)
}

fn ok(mut respond: Respond, text: String) {
    let mut stream = respond
        .send_response(http::Response::new(()), false)
        .expect("response");
    stream.send_data(text.into(), true).expect("body");
}

#[tokio::test]
async fn an_upload_may_take_longer_than_the_limit_on_silence() {
    let (listener, endpoint) = listen().await;
    serve(listener, |request, respond| async move {
        let length = request.headers()["content-length"].clone();
        let size = read(request, Duration::from_millis(60)).await;
        ok(respond, format!("{size:?} {length:?}"));
    });
    // 64 pieces take 3.8 s, the last ones after the client let go of them 0.3 s.
    let silence = Duration::from_millis(1500);
    let started = Instant::now();
    let answer = send(&uplinks(silence), &endpoint, MB).await;
    assert!(started.elapsed() > 2 * silence, "{:?}", started.elapsed());
    let answer = answer.expect("answer").text().await.expect("text");
    assert_eq!(answer, format!("Some({MB}) \"{MB}\""), "nothing is lost");
}

#[tokio::test]
async fn an_upload_that_stops_ends_after_the_limit() {
    let (listener, endpoint) = listen().await;
    serve(listener, |request, respond| async move {
        std::future::pending::<()>().await;
        drop((request, respond));
    });
    let uplinks = uplinks(Duration::from_millis(300));
    let text = failure(&uplinks, &endpoint, MB).await;
    assert!(
        text.starts_with("the upload did not move for 0.3 s"),
        "{text}"
    );
    assert!(text.contains(" of 1024 KB uploaded, "), "{text}");
    until(&uplinks, &endpoint, (0, 0)).await;
}

#[tokio::test]
async fn a_missing_answer_has_the_whole_limit_after_the_upload() {
    let (listener, endpoint) = listen().await;
    serve(listener, |request, respond| async move {
        read(request, Duration::ZERO).await;
        std::future::pending::<()>().await;
        drop(respond);
    });
    let text = failure(&uplinks(Duration::from_millis(300)), &endpoint, 1000).await;
    assert!(text.starts_with("no answer for 0.3 s (1 of 1 KB"), "{text}");
}

#[tokio::test]
async fn an_answer_may_take_longer_than_the_limit_on_silence() {
    let (listener, endpoint) = listen().await;
    serve(listener, |_, mut respond| async move {
        let mut stream = respond
            .send_response(http::Response::new(()), false)
            .expect("response");
        for end in [false, false, false, true] {
            tokio::time::sleep(Duration::from_millis(500)).await;
            stream.send_data("x".into(), end).expect("body");
        }
    });
    let uplinks = uplinks(Duration::from_millis(1500));
    let answer = send(&uplinks, &endpoint, 10).await.expect("answer");
    assert_eq!(answer.text().await.expect("text"), "xxxx");
}

#[tokio::test]
async fn an_answer_that_stops_ends_after_the_limit() {
    let (listener, endpoint) = listen().await;
    serve(listener, |_, mut respond| async move {
        let mut stream = respond
            .send_response(http::Response::new(()), false)
            .expect("response");
        stream.send_data("begin".into(), false).expect("body");
        std::future::pending::<()>().await;
    });
    let uplinks = uplinks(Duration::from_millis(300));
    let answer = send(&uplinks, &endpoint, 10).await.expect("answer");
    assert_eq!(answer.url().as_str(), format!("{endpoint}/v1/messages"));
    let text = error_chain(&answer.bytes().await.expect_err("cut"));
    assert!(text.contains("no byte of the answer for 0.3 s"), "{text}");
}

#[tokio::test]
async fn a_failed_send_names_its_reason() {
    // Nobody listens on a port that was just given back.
    let (listener, endpoint) = listen().await;
    drop(listener);
    let uplinks = uplinks(Duration::from_secs(5));
    let text = failure(&uplinks, &endpoint, MB).await;
    assert!(text.contains("error sending request for url"), "{text}");
    assert!(text.contains("Connection refused"), "{text}");
    assert!(text.contains("(0 of 1024 KB uploaded, "), "{text}");

    // A server that breaks off in the middle of the upload.
    let (listener, endpoint) = listen().await;
    serve(listener, |request, mut respond| async move {
        let _ = request.into_body().data().await;
        respond.send_reset(h2::Reason::INTERNAL_ERROR);
    });
    let text = failure(&uplinks, &endpoint, MB).await;
    assert!(text.contains("unexpected internal error"), "{text}");
    assert!(!text.contains("(0 of 1024 KB uploaded, "), "{text}");
}

#[tokio::test]
async fn a_request_the_server_did_not_process_goes_out_again() {
    for refusals in [2, 3] {
        let seen = Arc::new(AtomicUsize::new(0));
        let (listener, endpoint) = listen().await;
        let count = Arc::clone(&seen);
        serve(listener, move |request, mut respond| {
            let refuse = count.fetch_add(1, Ordering::SeqCst) < refusals;
            async move {
                if refuse {
                    respond.send_reset(h2::Reason::REFUSED_STREAM);
                } else {
                    let size = read(request, Duration::ZERO).await;
                    ok(respond, format!("{size:?}"));
                }
            }
        });
        let uplinks = uplinks(Duration::from_secs(5));
        let answer = send(&uplinks, &endpoint, MB).await;
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        match refusals {
            2 => assert_eq!(
                answer.expect("answer").text().await.expect("text"),
                format!("Some({MB})")
            ),
            _ => {
                let text = answer.expect_err("refused").to_string();
                assert!(text.contains("refused stream"), "{text}");
            }
        }
    }
}

/// What a server got: the encoding, the size on the line, and the request.
type Got = Arc<Mutex<Vec<(Option<HeaderValue>, usize, Bytes)>>>;

/// A server that takes one request at a time and answers `bad` with 400. With
/// `refusal` it answers what is compressed with that, before it has read it, and does
/// not end that answer. With `go` it takes more at a time, and waits before it refuses.
async fn picky(refusal: Option<u16>, go: Option<Arc<tokio::sync::Semaphore>>) -> (String, Got) {
    let (listener, endpoint) = listen().await;
    let got = Got::default();
    let seen = Arc::clone(&got);
    let one_at_a_time = go.is_none();
    serve_with(listener, one_at_a_time, move |request, mut respond| {
        let (seen, go) = (Arc::clone(&seen), go.clone());
        async move {
            let answer = |status: u16| http::Response::builder().status(status).body(());
            let encoding = request.headers().get(CONTENT_ENCODING).cloned();
            if let (Some(status), Some(_)) = (refusal, &encoding) {
                lock(&seen).push((encoding, 0, Bytes::new()));
                if let Some(go) = go {
                    go.acquire().await.expect("open").forget();
                }
                let answer = answer(status).expect("response");
                let mut open = respond.send_response(answer, false).expect("sent");
                read(request, Duration::ZERO).await;
                // Until the client lets go of it.
                let _ = std::future::poll_fn(|cx| open.poll_reset(cx)).await;
                return;
            }
            let mut body = Vec::new();
            let mut data = request.into_body();
            while let Some(Ok(part)) = data.data().await {
                body.extend_from_slice(&part);
                let _ = data.flow_control().release_capacity(part.len());
            }
            let size = body.len();
            if encoding.is_some() {
                body = zstd::decode_all(&body[..]).expect("zstd");
            }
            let status = if body == b"bad" { 400 } else { 200 };
            lock(&seen).push((encoding, size, body.into()));
            let _ = respond.send_response(answer(status).expect("response"), true);
        }
    });
    (endpoint, got)
}

/// The status that a request with this body ends with.
async fn status(uplinks: &Uplinks, endpoint: &str, body: Bytes) -> u16 {
    let request = ProviderRequest { body, ..post(0) };
    let answer = uplinks
        .send(endpoint, &request, Priority::First, &mut None)
        .await;
    answer.expect("answer").status().as_u16()
}

/// Codex requests are JSON, and a long conversation is a megabyte of it.
#[tokio::test]
async fn a_request_to_openai_is_compressed_and_no_other() {
    let (endpoint, got) = picky(None, None).await;
    let mut uplinks = uplinks(Duration::from_secs(5));
    assert_eq!(uplinks.zstd, "https://chatgpt.com/backend-api/codex");
    uplinks.zstd = format!("{endpoint}/codex");
    for path in ["codex-custom", "codex/"] {
        let answer = send(&uplinks, &format!("{endpoint}/{path}"), MB).await;
        drop(answer.expect("answer"));
    }
    let got = lock(&got);
    let [(None, plain, first), (Some(encoding), packed, second)] = &got[..] else {
        panic!("{} requests", got.len());
    };
    assert_eq!(*plain, MB);
    assert_eq!(encoding, "zstd");
    assert!(*packed < MB / 100, "{packed}");
    assert_eq!(first, second);
}

/// Nothing here can ask OpenAI. Should it refuse, llmux finds out with the first
/// request and nobody notices. Once it has taken one, a 400 is about the request. Any
/// other error is no refusal: after a 5xx the model may have run.
#[tokio::test]
async fn a_refused_compressed_request_goes_out_plain() {
    // Too much for one round trip, and nothing that zstd could make smaller.
    let mut noise = 1_u32;
    let good: Bytes = std::iter::repeat_with(|| {
        noise ^= noise << 13;
        noise ^= noise >> 17;
        noise ^= noise << 5;
        noise as u8
    })
    .take(300 << 10)
    .collect();
    let (zstd, plain) = (Some(HeaderValue::from_static("zstd")), None);
    let taken = vec![&zstd, &plain, &zstd, &zstd];
    let refused = vec![&zstd, &plain, &zstd, &plain, &plain];
    for (refusal, answers, sent) in [
        (None, [400, 200, 400], taken),
        (Some(415), [400, 200, 400], refused.clone()),
        (Some(400), [400, 200, 400], refused.clone()),
        (Some(422), [400, 200, 400], refused),
        (Some(429), [429; 3], vec![&zstd; 3]),
        (Some(502), [502; 3], vec![&zstd; 3]),
    ] {
        let (endpoint, got) = picky(refusal, None).await;
        let mut uplinks = uplinks(Duration::from_secs(5));
        uplinks.zstd = endpoint.clone();
        for (body, answer) in ["bad".into(), good.clone(), "bad".into()]
            .into_iter()
            .zip(answers)
        {
            let got = status(&uplinks, &endpoint, body).await;
            assert_eq!(got, answer, "{refusal:?}");
        }
        let got = lock(&got);
        let encodings: Vec<_> = got.iter().map(|(encoding, ..)| encoding).collect();
        assert_eq!(encodings, sent, "{refusal:?}");
        let whole = got.iter().filter(|(.., body)| *body == good).count();
        assert_eq!(whole, usize::from(answers[1] == 200), "{refusal:?}");
    }
}

/// Two requests are on their way when the first refusal comes. The second one is
/// refused after llmux has learned that plain works. It may have learned before that
/// zstd does: a backend can change its mind, and the next request goes out plain.
#[tokio::test]
async fn a_request_that_was_already_compressed_goes_out_plain_too() {
    for (refusal, known) in [(415, None), (422, None), (415, Some(true))] {
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let (endpoint, got) = picky(Some(refusal), Some(Arc::clone(&go))).await;
        let mut uplinks = uplinks(Duration::from_secs(5));
        uplinks.zstd = endpoint.clone();
        *lock(&uplinks.takes_zstd) = known;
        let in_turn = async {
            while lock(&got).len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            go.add_permits(1);
            while *lock(&uplinks.takes_zstd) != Some(false) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            go.add_permits(1);
        };
        let one = || status(&uplinks, &endpoint, "good".into());
        let all = async { tokio::join!(in_turn, one(), one()) };
        let all = tokio::time::timeout(Duration::from_secs(10), all).await;
        let ((), first, second) = all.expect("both are answered");
        assert_eq!(
            [first, second, one().await],
            [200; 3],
            "{refusal} {known:?}"
        );
        let got = lock(&got);
        let packed: Vec<_> = got
            .iter()
            .map(|(encoding, ..)| encoding.is_some())
            .collect();
        assert_eq!(
            packed,
            [true, true, false, false, false],
            "{refusal} {known:?}"
        );
    }
}

/// The answer to a compressed request can come after a later one was refused.
#[test]
fn a_late_success_does_not_undo_a_refusal() {
    let uplinks = uplinks(Duration::from_secs(5));
    let shown = [true, true, false, true, false];
    let new = shown.map(|takes_zstd| uplinks.learn(takes_zstd));
    assert_eq!(new, [true, false, true, false, false]);
    assert_eq!(*lock(&uplinks.takes_zstd), Some(false));
}

/// Over a line that carries 400 KB per second for all requests together.
#[tokio::test]
async fn large_requests_take_turns_over_http2() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("address"));
    let going = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
    let seen = Arc::clone(&going);
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut connection = handshake(tcp, false).await;
        let free = Arc::new(Mutex::new(Instant::now()));
        while let Some(Ok((request, respond))) = connection.accept().await {
            let (free, seen) = (Arc::clone(&free), Arc::clone(&seen));
            tokio::spawn(async move {
                let now = seen.0.fetch_add(1, Ordering::SeqCst) + 1;
                seen.1.fetch_max(now, Ordering::SeqCst);
                let mut body = request.into_body();
                let mut through = Instant::now();
                // The next one starts when the last pieces left the client,
                // so an upload is over for this count when only those are due.
                let mut due = (300 << 10) - 6 * PIECE;
                while let Some(Ok(data)) = body.data().await {
                    if due > 0 && data.len() >= due {
                        seen.0.fetch_sub(1, Ordering::SeqCst);
                    }
                    due = due.saturating_sub(data.len());
                    {
                        let mut free = lock(&free);
                        let takes = Duration::from_secs_f64(data.len() as f64 / 400e3);
                        *free = (*free).max(Instant::now()) + takes;
                        through = *free + Duration::from_millis(40);
                    }
                    let mut confirm = body.flow_control().clone();
                    tokio::spawn(async move {
                        tokio::time::sleep_until(through).await;
                        let _ = confirm.release_capacity(data.len());
                    });
                }
                tokio::time::sleep_until(through).await;
                ok(respond, String::new());
            });
        }
    });
    let uplinks = Arc::new(uplinks(Duration::from_secs(60)));
    for send in send_all(&uplinks, &endpoint, 10, 300 << 10) {
        send.await.expect("task").expect("answer");
    }
    let most = going.1.load(Ordering::SeqCst);
    assert!((ALWAYS..=5).contains(&most), "{most} of 10 at once");
}

#[tokio::test]
async fn small_and_urgent_requests_pass_the_queue_and_who_left_is_not_in_it() {
    let (listener, endpoint) = listen().await;
    serve(listener, |request, respond| async move {
        if request.headers()["content-length"] == MB.to_string().as_str() {
            std::future::pending::<()>().await;
        }
        read(request, Duration::ZERO).await;
        ok(respond, String::new());
    });
    let uplinks = Arc::new(uplinks(Duration::from_secs(60)));
    let sends = send_all(&uplinks, &endpoint, ALWAYS + 2, MB);
    until(&uplinks, &endpoint, (ALWAYS, 2)).await;
    let small = send(&uplinks, &endpoint, LARGE - 1).await;
    drop(small.expect("answer"));
    let mut sent = None;
    let urgent = post(2 * MB);
    let answer = uplinks
        .send(&endpoint, &urgent, Priority::Now, &mut sent)
        .await;
    drop(answer.expect("answer"));
    assert!(sent.is_some());
    until(&uplinks, &endpoint, (ALWAYS, 2)).await;
    let (listener, other) = listen().await;
    serve(listener, |request, respond| async move {
        read(request, Duration::ZERO).await;
        ok(respond, String::new());
    });
    let elsewhere = send(&uplinks, &other, MB).await;
    drop(elsewhere.expect("another upstream has its own line"));
    for send in sends {
        send.abort();
    }
    until(&uplinks, &endpoint, (0, 0)).await;
}

#[tokio::test]
async fn the_wait_is_not_part_of_the_time_since_the_request_was_sent() {
    let (listener, endpoint) = listen().await;
    let (go, wait) = tokio::sync::watch::channel(false);
    serve(listener, move |request, respond| {
        let mut wait = wait.clone();
        async move {
            let _ = wait.wait_for(|go| *go).await;
            read(request, Duration::ZERO).await;
            ok(respond, String::new());
        }
    });
    let uplinks = Arc::new(uplinks(Duration::from_secs(60)));
    let before = send_all(&uplinks, &endpoint, ALWAYS, MB);
    until(&uplinks, &endpoint, (ALWAYS, 0)).await;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        go.send(true).expect("server");
    });
    let (asked, mut sent) = (std::time::Instant::now(), None);
    let request = post(MB);
    let answer = uplinks
        .send(&endpoint, &request, Priority::First, &mut sent)
        .await;
    drop(answer.expect("answer"));
    let waited = sent.expect("sent") - asked;
    assert!(waited > Duration::from_millis(300), "{waited:?}");
    for send in before {
        send.await.expect("task").expect("answer");
    }
}

/// Upload `count` requests of 1 MB at once over a line with `rate` bytes per
/// second and a round trip of 80 ms, in virtual time. Returns the most uploads
/// at the same time, and when each was through, in seconds.
async fn upload(count: usize, rate: usize) -> (usize, Vec<f64>) {
    let line = Arc::new(Line::default());
    let free = Arc::new(Mutex::new(Instant::now()));
    let began = Instant::now();
    let uploads: Vec<_> = (0..count)
        .map(|_| {
            let (line, free) = (Arc::clone(&line), Arc::clone(&free));
            tokio::spawn(async move {
                let upload = line.start(MB, Priority::First).await;
                let most = lock(&line.0).going.len();
                let mut confirmed = VecDeque::new();
                for _ in 0..MB / PIECE {
                    if confirmed.len() == UNCONFIRMED {
                        let first = confirmed.pop_front().expect("a piece");
                        tokio::time::sleep_until(first).await;
                    }
                    upload.slot.moved(PIECE);
                    let mut free = lock(&free);
                    let takes = Duration::from_secs_f64(PIECE as f64 / rate as f64);
                    *free = (*free).max(Instant::now()) + takes;
                    confirmed.push_back(*free + 80 * MS);
                }
                let last = confirmed.pop_back().expect("a piece");
                tokio::time::sleep_until(last).await;
                (most, began.elapsed().as_secs_f64())
            })
        })
        .collect();
    let (mut most, mut through) = (0, Vec::new());
    for upload in uploads {
        let (going, at) = upload.await.expect("upload");
        most = most.max(going);
        through.push(at);
    }
    through.sort_by(f64::total_cmp);
    (most, through)
}

#[tokio::test(start_paused = true)]
async fn large_requests_take_turns_on_a_slow_line() {
    // 18 MB at 200 KB/s: 92 s. All at once, each of them would take that long.
    let (most, through) = upload(18, 200 << 10).await;
    assert!(most <= 4, "{most} at 200 KB/s");
    assert!(through[1] < 21.0, "{through:?}");
    assert!(through[8] < 57.0, "{through:?}");
    assert!(through[17] < 94.0, "no time is lost: {through:?}");
}

#[tokio::test(start_paused = true)]
async fn a_line_that_stays_full_does_not_let_more_in() {
    // 4 minutes. The shortest round trip must not become that of a full line.
    let (most, through) = upload(240, 1 << 20).await;
    assert!((3..=8).contains(&most), "{most} at 1 MB/s");
    assert!(through[239] < 242.0, "no time is lost");
}

#[tokio::test(start_paused = true)]
async fn nobody_waits_for_long_on_a_fast_line() {
    // 18 MB at 50 MB/s. A round trip limits each upload to 1.3 s, not the line.
    let (most, through) = upload(18, 50 << 20).await;
    assert_eq!(most, 18);
    assert!(through[17] < 2.0, "{through:?}");
}

#[tokio::test]
async fn an_upload_that_goes_on_after_the_answer_keeps_its_place() {
    let (listener, endpoint) = listen().await;
    let (end, ended) = tokio::sync::watch::channel(false);
    serve(listener, move |request, respond| {
        let mut ended = ended.clone();
        async move {
            ok(respond, "too large".into());
            let _ = ended.wait_for(|ended| *ended).await;
            drop(request);
        }
    });
    let uplinks = uplinks(Duration::from_secs(60));
    let answer = send(&uplinks, &endpoint, MB).await.expect("answer");
    assert_eq!(answer.text().await.expect("text"), "too large");
    assert_eq!(counts(&uplinks, &endpoint), (1, 0));
    end.send(true).expect("server");
    until(&uplinks, &endpoint, (0, 0)).await;
}

const MS: Duration = Duration::from_millis(1);

/// A line whose shortest round trip is 80 ms, with uploads that moved just now
/// and whose last round trip took `round_trips` milliseconds.
fn line(round_trips: &[Option<u32>], now: Instant) -> State {
    let mut state = State::default();
    state.shortest.add(80 * MS, now, true);
    for (id, round_trip) in round_trips.iter().enumerate() {
        let upload = Going {
            large: true,
            left: MB,
            moved: now,
            pieces: VecDeque::new(),
            round_trip: round_trip.map(|ms| ms * MS),
        };
        state.going.insert(id as u64, upload);
    }
    state.waiting = BTreeSet::from([(now, 100), (now, 101)]);
    state
}

#[test]
fn a_large_request_starts_while_the_line_is_not_full() {
    let now = Instant::now();
    let starts = |round_trips: &[Option<u32>]| line(round_trips, now).may_start((now, 100), now);
    assert!(starts(&[Some(9000)]), "two may always run");
    // Full is 1.5 x 80 + 100 = 220 ms. A third one makes 146 ms to 219 ms.
    assert!(starts(&[Some(146), Some(146)]));
    assert!(!starts(&[Some(148), Some(148)]), "the line is full");
    assert!(!starts(&[None, None]), "nothing is known yet");
    assert!(starts(&[Some(80), Some(80), Some(80), None]));
    let two_new = [Some(80), Some(80), Some(80), None, None];
    assert!(!starts(&two_new), "first see what they do");
    let one_is_slow = [Some(80), Some(9000), Some(80)];
    assert!(starts(&one_is_slow), "that is not the line");
}

#[tokio::test(start_paused = true)]
async fn an_agent_lets_conversations_pass_for_five_minutes() {
    let line = Line::default();
    let agent = Place::new(&line, MB, Priority::Later);
    let first = |place: &Place| lock(&line.0).may_start(place.key, Instant::now());
    assert!(first(&agent));
    tokio::time::sleep(YIELD - MINUTE).await;
    let person = Place::new(&line, MB, Priority::First);
    assert!(first(&person) && !first(&agent));
    tokio::time::sleep(2 * MINUTE).await;
    let late = Place::new(&line, MB, Priority::First);
    assert!(first(&person) && !first(&late));
    drop(person);
    assert!(first(&agent) && !first(&late), "not for ever");
    drop(agent);
    assert!(first(&late));
}

#[test]
fn an_upload_that_is_through_or_stuck_holds_up_nobody() {
    let now = Instant::now();
    let mut state = line(&[Some(80), Some(80)], now);
    assert!(
        !state.may_start((now, 100), now + 281 * MS),
        "nothing moves"
    );
    assert!(!state.may_start((now, 100), now + STUCK - MS));
    assert!(state.may_start((now, 100), now + STUCK));
    state = line(&[Some(900), Some(900)], now);
    assert!(!state.may_start((now, 100), now));
    state.moved(0, MB, now);
    assert!(state.may_start((now, 100), now), "one is through");
}

#[test]
fn a_round_trip_is_the_time_until_the_first_piece_is_confirmed() {
    let now = Instant::now();
    let mut state = line(&[None], now);
    state.shortest = Shortest::default();
    for ms in [0, 1, 2, 3, 4] {
        state.moved(0, PIECE, now + ms * MS);
    }
    assert_eq!(state.going[&0].round_trip, None);
    state.moved(0, PIECE, now + 90 * MS);
    state.moved(0, PIECE, now + 95 * MS);
    assert_eq!(state.going[&0].round_trip, Some(94 * MS));
    assert_eq!(state.shortest.get(), Some(90 * MS));
    assert_eq!(state.going[&0].left, MB - 7 * PIECE);
}

#[test]
fn the_shortest_round_trip_is_of_the_last_two_minutes() {
    let now = Instant::now();
    let mut shortest = Shortest::default();
    assert_eq!(shortest.get(), None);
    shortest.add(90 * MS, now, true);
    shortest.add(50 * MS, now + MINUTE / 2, true);
    shortest.add(70 * MS, now + MINUTE, true);
    assert_eq!(shortest.get(), Some(50 * MS));
    shortest.add(80 * MS, now + 2 * MINUTE, true);
    assert_eq!(shortest.get(), Some(70 * MS));
    shortest.add(300 * MS, now + 9 * MINUTE, false);
    assert_eq!(shortest.get(), Some(70 * MS), "a full line says nothing");
    shortest.add(300 * MS, now + 9 * MINUTE, true);
    assert_eq!(shortest.get(), Some(300 * MS), "another line");
}
