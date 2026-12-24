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
    uplinks.send(endpoint, &post(size), false, &mut None).await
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
async fn handshake(tcp: TcpStream) -> h2::server::Connection<TcpStream, Bytes> {
    let mut server = h2::server::Builder::new();
    server.initial_connection_window_size((1 << 31) - 1);
    server.handshake(tcp).await.expect("handshake")
}

/// Serve every request of every connection with `answer`.
fn serve<F>(listener: TcpListener, answer: impl Fn(Request, Respond) -> F + Send + Sync + 'static)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let answer = Arc::clone(&answer);
            tokio::spawn(async move {
                let mut connection = handshake(tcp).await;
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

/// Over a line that carries 400 KB per second for all requests together.
#[tokio::test]
async fn large_requests_take_turns_over_http2() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("address"));
    let going = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
    let seen = Arc::clone(&going);
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut connection = handshake(tcp).await;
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
    for send in send_all(&uplinks, &endpoint, AT_ONCE + 4, 300 << 10) {
        send.await.expect("task").expect("answer");
    }
    assert_eq!(going.1.load(Ordering::SeqCst), AT_ONCE);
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
    let sends = send_all(&uplinks, &endpoint, AT_ONCE + 2, MB);
    until(&uplinks, &endpoint, (AT_ONCE, 2)).await;
    let small = send(&uplinks, &endpoint, LARGE - 1).await;
    drop(small.expect("answer"));
    let mut sent = None;
    let urgent = post(2 * MB);
    let answer = uplinks.send(&endpoint, &urgent, true, &mut sent).await;
    drop(answer.expect("answer"));
    assert!(sent.is_some());
    until(&uplinks, &endpoint, (AT_ONCE, 2)).await;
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
    serve(listener, |request, respond| async move {
        // 1 MB in 0.6 s.
        read(request, Duration::from_millis(10)).await;
        ok(respond, String::new());
    });
    let uplinks = Arc::new(uplinks(Duration::from_secs(60)));
    let before = send_all(&uplinks, &endpoint, AT_ONCE, MB);
    until(&uplinks, &endpoint, (AT_ONCE, 0)).await;
    let (asked, mut sent) = (std::time::Instant::now(), None);
    let answer = uplinks.send(&endpoint, &post(MB), false, &mut sent).await;
    drop(answer.expect("answer"));
    let waited = sent.expect("sent") - asked;
    assert!(waited > Duration::from_millis(200), "{waited:?}");
    for send in before {
        send.await.expect("task").expect("answer");
    }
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

#[test]
fn an_upload_that_is_through_or_stuck_holds_up_nobody() {
    let now = Instant::now();
    let mut state = State {
        waiting: VecDeque::from([100, 101]),
        ..State::default()
    };
    let upload = Going {
        large: true,
        left: 1,
        moved: now,
    };
    for id in 1..AT_ONCE as u64 {
        state.going.insert(id, upload);
    }
    let small = Going {
        large: false,
        ..upload
    };
    state.going.insert(50, small);
    assert!(state.may_start(100, now), "one place is free");
    assert!(!state.may_start(101, now), "not its turn");
    state.going.insert(60, upload);
    assert!(!state.may_start(100, now));
    let later = now + STUCK;
    assert!(!state.may_start(100, later - Duration::from_millis(1)));
    assert!(state.may_start(100, later), "they are stuck");
    state.going.insert(60, Going { left: 0, ..upload });
    assert!(state.may_start(100, now), "one is through");
}
