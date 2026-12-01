mod request;
mod response;

use clap::Parser;
use rand::{Rng, SeedableRng};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, RwLock};
use tokio::time::delay_for;

/// Contains information parsed from the command-line invocation of balancebeam. The Clap macros
/// provide a fancy way to automatically construct a command-line argument parser.
#[derive(Parser, Debug)]
#[clap(about = "Fun with load balancing")]
struct CmdOptions {
    #[clap(
        short,
        long,
        help = "IP/port to bind to",
        default_value = "0.0.0.0:1100"
    )]
    bind: String,
    #[clap(short, long, help = "Upstream host to forward requests to")]
    upstream: Vec<String>,
    #[clap(
        long,
        help = "Perform active health checks on this interval (in seconds)",
        default_value = "10"
    )]
    active_health_check_interval: usize,
    #[clap(
        long,
        help = "Path to send request to for active health checks",
        default_value = "/"
    )]
    active_health_check_path: String,
    #[clap(
        long,
        help = "Maximum number of requests to accept per IP per minute (0 = unlimited)",
        default_value = "0"
    )]
    max_requests_per_minute: usize,
}

/// Fixed-window rate limiter state shared across connection tasks.
struct RateLimiter {
    /// Start of the current 60-second window
    window_start: Instant,
    /// Request counts keyed by client IP for the current window
    counts: HashMap<String, usize>,
}

/// Contains information about the state of balancebeam (e.g. what servers we are currently proxying
/// to, what servers have failed, rate limiting counts, etc.)
///
/// You should add fields to this struct in later milestones.
struct ProxyState {
    /// How frequently we check whether upstream servers are alive (Milestone 4)
    active_health_check_interval: usize,
    /// Where we should send requests when doing active health checks (Milestone 4)
    active_health_check_path: String,
    /// Maximum number of requests an individual IP can make in a minute (Milestone 5)
    max_requests_per_minute: usize,
    /// Addresses of servers that we are proxying to
    upstream_addresses: Vec<String>,
    /// Indices into `upstream_addresses` that are currently considered alive
    alive_upstreams: RwLock<Vec<usize>>,
    /// Per-IP request counters for rate limiting
    rate_limiter: Mutex<RateLimiter>,
}

#[tokio::main]
async fn main() {
    // Initialize the logging library. You can print log messages using the `log` macros:
    // https://docs.rs/log/0.4.8/log/ You are welcome to continue using print! statements; this
    // just looks a little prettier.
    if let Err(_) = std::env::var("RUST_LOG") {
        std::env::set_var("RUST_LOG", "debug");
    }
    pretty_env_logger::init();

    // Parse the command line arguments passed to this program
    let options = CmdOptions::parse();
    if options.upstream.len() < 1 {
        log::error!("At least one upstream server must be specified using the --upstream option.");
        std::process::exit(1);
    }

    // Start listening for connections
    let mut listener = match TcpListener::bind(&options.bind).await {
        Ok(listener) => listener,
        Err(err) => {
            log::error!("Could not bind to {}: {}", options.bind, err);
            std::process::exit(1);
        }
    };
    log::info!("Listening for requests on {}", options.bind);

    // Handle incoming connections
    let n_upstreams = options.upstream.len();
    let state = Arc::new(ProxyState {
        upstream_addresses: options.upstream,
        alive_upstreams: RwLock::new((0..n_upstreams).collect()),
        active_health_check_interval: options.active_health_check_interval,
        active_health_check_path: options.active_health_check_path,
        max_requests_per_minute: options.max_requests_per_minute,
        rate_limiter: Mutex::new(RateLimiter {
            window_start: Instant::now(),
            counts: HashMap::new(),
        }),
    });

    // Background task: periodically probe upstreams and update alive_upstreams.
    {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            active_health_check(state).await;
        });
    }

    // Tokio tasks are cheap; spawn one per connection instead of a thread pool.
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    handle_connection(stream, &state).await;
                });
            }
            Err(err) => {
                log::error!("Failed to accept connection: {}", err);
            }
        }
    }
}

/// Probe a single upstream with GET active_health_check_path. Returns true on HTTP 200.
async fn check_upstream_health(state: &ProxyState, idx: usize) -> bool {
    let addr = &state.upstream_addresses[idx];
    let mut stream = match TcpStream::connect(addr).await {
        Ok(stream) => stream,
        Err(err) => {
            log::warn!("Health check: failed to connect to {}: {}", addr, err);
            return false;
        }
    };

    let request = http::Request::builder()
        .method(http::Method::GET)
        .uri(&state.active_health_check_path)
        .header("Host", addr)
        .body(Vec::new())
        .unwrap();

    if let Err(err) = request::write_to_stream(&request, &mut stream).await {
        log::warn!("Health check: failed to write to {}: {}", addr, err);
        return false;
    }

    match response::read_from_stream(&mut stream, &http::Method::GET).await {
        Ok(resp) => resp.status().as_u16() == 200,
        Err(err) => {
            log::warn!("Health check: failed to read from {}: {:?}", addr, err);
            false
        }
    }
}

/// Periodically health-check every upstream and push updates into alive_upstreams.
async fn active_health_check(state: Arc<ProxyState>) {
    let interval = Duration::from_secs(state.active_health_check_interval as u64);
    loop {
        delay_for(interval).await;

        for idx in 0..state.upstream_addresses.len() {
            let healthy = check_upstream_health(&state, idx).await;
            let mut alive = state.alive_upstreams.write().await;
            if healthy {
                if !alive.contains(&idx) {
                    log::info!(
                        "Upstream {} restored by active health check",
                        state.upstream_addresses[idx]
                    );
                    alive.push(idx);
                }
            } else {
                if alive.iter().any(|&i| i == idx) {
                    log::warn!(
                        "Upstream {} marked dead by active health check",
                        state.upstream_addresses[idx]
                    );
                }
                alive.retain(|&i| i != idx);
            }
        }
    }
}

/// Returns true if the request is allowed, false if it should be rejected with 429.
async fn check_rate_limit(state: &ProxyState, client_ip: &str) -> bool {
    if state.max_requests_per_minute == 0 {
        return true;
    }

    let mut limiter = state.rate_limiter.lock().await;
    let now = Instant::now();
    // Fixed window: reset all counters when the minute rolls over.
    if now.duration_since(limiter.window_start) >= Duration::from_secs(60) {
        limiter.counts.clear();
        limiter.window_start = now;
    }

    let count = limiter.counts.entry(client_ip.to_string()).or_insert(0);
    *count += 1;
    *count <= state.max_requests_per_minute
}

async fn connect_to_upstream(state: &ProxyState) -> Result<TcpStream, io::Error> {
    let mut rng = rand::rngs::StdRng::from_entropy();
    loop {
        // Pick a live upstream under a short read lock (don't hold it across connect).
        let upstream_idx = {
            let alive = state.alive_upstreams.read().await;
            if alive.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "All upstream servers are dead",
                ));
            }
            alive[rng.gen_range(0, alive.len())]
        };
        let upstream_ip = &state.upstream_addresses[upstream_idx];

        match TcpStream::connect(upstream_ip).await {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                log::error!("Failed to connect to upstream {}: {}", upstream_ip, err);
                // Mark this upstream dead, then try another.
                let mut alive = state.alive_upstreams.write().await;
                alive.retain(|&idx| idx != upstream_idx);
                if alive.is_empty() {
                    return Err(err);
                }
            }
        }
    }
}

async fn send_response(client_conn: &mut TcpStream, response: &http::Response<Vec<u8>>) {
    let client_ip = client_conn.peer_addr().unwrap().ip().to_string();
    log::info!("{} <- {}", client_ip, response::format_response_line(&response));
    if let Err(error) = response::write_to_stream(&response, client_conn).await {
        log::warn!("Failed to send response to client: {}", error);
        return;
    }
}

async fn handle_connection(mut client_conn: TcpStream, state: &ProxyState) {
    let client_ip = client_conn.peer_addr().unwrap().ip().to_string();
    log::info!("Connection received from {}", client_ip);

    // Open a connection to a random destination server
    let mut upstream_conn = match connect_to_upstream(state).await {
        Ok(stream) => stream,
        Err(_error) => {
            let response = response::make_http_error(http::StatusCode::BAD_GATEWAY);
            send_response(&mut client_conn, &response).await;
            return;
        }
    };
    let upstream_ip = upstream_conn.peer_addr().unwrap().ip().to_string();

    // The client may now send us one or more requests. Keep trying to read requests until the
    // client hangs up or we get an error.
    loop {
        // Read a request from the client
        let mut request = match request::read_from_stream(&mut client_conn).await {
            Ok(request) => request,
            // Handle case where client closed connection and is no longer sending requests
            Err(request::Error::IncompleteRequest(0)) => {
                log::debug!("Client finished sending requests. Shutting down connection");
                return;
            }
            // Handle I/O error in reading from the client
            Err(request::Error::ConnectionError(io_err)) => {
                log::info!("Error reading request from client stream: {}", io_err);
                return;
            }
            Err(error) => {
                log::debug!("Error parsing request: {:?}", error);
                let response = response::make_http_error(match error {
                    request::Error::IncompleteRequest(_)
                    | request::Error::MalformedRequest(_)
                    | request::Error::InvalidContentLength
                    | request::Error::ContentLengthMismatch => http::StatusCode::BAD_REQUEST,
                    request::Error::RequestBodyTooLarge => http::StatusCode::PAYLOAD_TOO_LARGE,
                    request::Error::ConnectionError(_) => http::StatusCode::SERVICE_UNAVAILABLE,
                });
                send_response(&mut client_conn, &response).await;
                continue;
            }
        };
        log::info!(
            "{} -> {}: {}",
            client_ip,
            upstream_ip,
            request::format_request_line(&request)
        );

        // Rate limit by client IP before forwarding to upstream.
        if !check_rate_limit(state, &client_ip).await {
            log::warn!("Rate limit exceeded for {}", client_ip);
            let response = response::make_http_error(http::StatusCode::TOO_MANY_REQUESTS);
            send_response(&mut client_conn, &response).await;
            continue;
        }

        // Add X-Forwarded-For header so that the upstream server knows the client's IP address.
        // (We're the ones connecting directly to the upstream server, so without this header, the
        // upstream server will only know our IP, not the client's.)
        request::extend_header_value(&mut request, "x-forwarded-for", &client_ip);

        // Forward the request to the server
        if let Err(error) = request::write_to_stream(&request, &mut upstream_conn).await {
            log::error!("Failed to send request to upstream {}: {}", upstream_ip, error);
            let response = response::make_http_error(http::StatusCode::BAD_GATEWAY);
            send_response(&mut client_conn, &response).await;
            return;
        }
        log::debug!("Forwarded request to server");

        // Read the server's response
        let response = match response::read_from_stream(&mut upstream_conn, request.method()).await {
            Ok(response) => response,
            Err(error) => {
                log::error!("Error reading response from server: {:?}", error);
                let response = response::make_http_error(http::StatusCode::BAD_GATEWAY);
                send_response(&mut client_conn, &response).await;
                return;
            }
        };
        // Forward the response to the client
        send_response(&mut client_conn, &response).await;
        log::debug!("Forwarded response to client");
    }
}
