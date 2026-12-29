use super::*;
use damson_transport::pairing::{MAX_CODE_BYTES, RelayCode};
use std::net::TcpListener;
use tokio::runtime::{Builder, Runtime};
use tokio::time::{sleep, timeout};

fn runtime() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn url(port: u16) -> RelayUrl {
    format!("http://{}:{port}/", Ipv4Addr::LOCALHOST)
        .parse()
        .unwrap()
}

#[test]
fn admitted_paths_keep_capacity_when_every_listener_slot_is_in_use() {
    let rt = runtime();
    rt.block_on(async {
        let connector =
            Connector::with_path_slots(rt.handle().clone(), 4, 2, [(1, url(65535))]).unwrap();
        let held = connector.pool.reserve(4).unwrap();
        assert_eq!(connector.available_slots(), 0);
        assert!(matches!(connector.pool.reserve(1),Err(e) if e.kind()==ErrorKind::WouldBlock));
        let one = connector.pool.path_slot().unwrap();
        let two = connector.pool.path_slot().unwrap();
        assert!(matches!(connector.pool.path_slot(),Err(e) if e.kind()==ErrorKind::WouldBlock));
        drop((one, two, held));
        assert_eq!(connector.available_slots(), 4);
        connector
            .close(Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
    });
}

#[test]
fn revoked_observation_releases_its_place_before_lookup() {
    let rt = runtime();
    rt.block_on(async {
        let c = Connector::with_path_slots(rt.handle().clone(), 1, 1, [(1, url(65535))]).unwrap();
        let pool = &c.pool;
        let ordinary = pool.reserve(1).unwrap();
        let path = pool.path_slot().unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        let active = AtomicBool::new(true);
        let wanted = || active.load(Ordering::Acquire);
        let waiting = pool.pending(pool.observation_slot(end, &wanted));
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("a full pool cannot grant an observation"),
            _ = tokio::task::yield_now() => {}
        }
        active.store(false, Ordering::Release);
        drop(path);
        assert_eq!(kind(waiting.await), ErrorKind::ConnectionAborted);
        assert_eq!(pool.slots.available_permits(), 1);
        assert!(pool.path_slot().is_ok());
        drop(ordinary);
        c.close(end).await.unwrap();
    });
}

#[test]
fn observation_waits_for_local_capacity_within_the_original_deadline() {
    let rt = runtime();
    rt.block_on(async {
        let c = Connector::with_path_slots(rt.handle().clone(), 1, 1, [(1, url(65535))]).unwrap();
        let pool = &c.pool;
        let held = pool.reserve(1).unwrap();
        let path = pool.path_slot().unwrap();
        let active = || true;
        let short = Instant::now() + Duration::from_millis(40);
        let expired = pool.pending(pool.observation_slot(short, &active)).await;
        assert_eq!(kind(expired), ErrorKind::TimedOut);
        assert_eq!(pool.slots.available_permits(), 0);

        let end = Instant::now() + Duration::from_secs(2);
        let first = pool.pending(pool.observation_slot(end, &active));
        let second = pool.pending(pool.observation_slot(end, &active));
        tokio::pin!(first, second);
        tokio::select! {
            biased;
            _ = &mut first => panic!("first waiter has no slot"),
            _ = &mut second => panic!("second waiter has no slot"),
            _ = tokio::task::yield_now() => {}
        }
        drop(path);
        let acquired = first.await.unwrap();
        assert_eq!(pool.slots.available_permits(), 0);
        let shutdown = c.close(Instant::now() + Duration::from_millis(40));
        let (canceled, closing) = tokio::join!(second, shutdown);
        assert_eq!(kind(canceled), ErrorKind::ConnectionAborted);
        assert_eq!(kind(closing), ErrorKind::TimedOut);
        drop((held, acquired));
        c.close(end).await.unwrap();
    });
}

#[test]
fn an_observed_port_is_reused_once_its_socket_closes() {
    use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
    let rt = runtime();
    rt.block_on(async {
        let hold = || {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = socket.local_addr().unwrap().port();
            (socket, SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        };
        let (held, at) = hold();
        let release = tokio::spawn(async move {
            sleep(Duration::from_millis(30)).await;
            drop(held);
        });
        let socket = endpoint::rebind(at, &|| true).await.unwrap();
        assert_eq!(socket.local_addr().unwrap(), SocketAddr::V4(at));
        release.await.unwrap();

        // Another owner keeps the port. Fail without choosing a new one.
        let (held, at) = hold();
        let wait = timeout(Duration::from_secs(2), endpoint::rebind(at, &|| true));
        assert_eq!(kind(wait.await.unwrap()), ErrorKind::AddrInUse);

        // A withdrawn approval ends the wait even after the port is free.
        let active = AtomicBool::new(true);
        let wanted = || active.load(Ordering::Acquire);
        let waiting = endpoint::rebind(at, &wanted);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("the port is still in use"),
            _ = tokio::task::yield_now() => {}
        }
        active.store(false, Ordering::Release);
        drop(held);
        assert_eq!(kind(waiting.await), ErrorKind::ConnectionAborted);
    });
}

#[test]
fn concurrent_listener_reservations_leave_the_path_allowance_available() {
    let rt = runtime();
    let connector =
        Connector::with_path_slots(rt.handle().clone(), 68, 8, [(1, url(65535))]).unwrap();
    let pool = &connector.pool;
    let _runtime = rt.enter();
    let held = pool.reserve(64).unwrap();
    let start = std::sync::Barrier::new(4);
    let grants = std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let _guard = pool.runtime.enter();
                    start.wait();
                    pool.reserve(1).unwrap()
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(connector.available_slots(), 0);
    let paths: Vec<_> = (0..8).map(|_| pool.path_slot().unwrap()).collect();
    assert_eq!(pool.slots.available_permits(), 0);
    drop((paths, grants, held));
    assert_eq!(connector.available_slots(), 68);
}

#[test]
fn operator_numbers_and_destinations_are_unique() {
    let rt = runtime();
    let connector = |list| Connector::new(rt.handle().clone(), 2, list);
    assert!(connector([(0, url(1)), (2, url(2))]).is_err());
    assert!(connector([(1, url(1)), (1, url(2))]).is_err());
    assert!(connector([(1, url(1)), (2, url(1))]).is_err());
    assert!(connector([(1, url(1)), (2, url(2))]).is_ok());
    assert!(Connector::new(rt.handle().clone(), 0, []).is_err());
    let a = "https://relay.example.org/".parse().unwrap();
    let b = "https://relay.example.org./".parse().unwrap();
    assert!(connector([(1, a), (2, b)]).is_err());
}

#[test]
fn operator_additions_keep_active_admission_and_shutdown_limits() {
    let rt = runtime();
    let _guard = rt.enter();
    let original = Connector::new(rt.handle().clone(), 2, [(7, url(1)), (19, url(2))]).unwrap();
    let held = original.pool.reserve(2).unwrap();
    let expanded = original
        .expanded([(7, url(1)), (19, url(2)), (40, url(3))])
        .unwrap();
    assert_eq!(expanded.operator_numbers().collect::<Vec<_>>(), [7, 19, 40]);
    assert_eq!(expanded.available_slots(), 0);
    assert!(expanded.pool.reserve(1).is_err());
    assert!(original.expanded([(7, url(1))]).is_err());
    assert!(original.expanded([(7, url(3)), (19, url(2))]).is_err());
    drop(held);
    assert_eq!(expanded.available_slots(), 2);
    rt.block_on(expanded.close(Instant::now() + Duration::from_secs(2)))
        .unwrap();
    assert!(original.pool.reserve(1).is_err());
}

#[test]
fn reject_paths_user_info_and_unencrypted_remote_hosts() {
    assert!(valid_relay(&url(1)));
    assert!(valid_relay(&"https://relay.example.org/".parse().unwrap()));
    for url in [
        "https://relay.example.org:0/",
        "https://relay.example.org/path/",
        "https://relay.example.org/?p",
        "https://relay.example.org/#f",
        "https://user@relay/",
        "http://localhost/",
        "http://relay.example.org/",
    ] {
        assert!(!valid_relay(&url.parse().unwrap()));
    }
}

fn route(number: u8) -> RelayRoute {
    RelayRoute {
        number,
        endpoint: *iroh::SecretKey::generate().public().as_bytes(),
    }
}

#[test]
fn listener_reservations_release_all_candidates_on_cancel_or_expiry() {
    let rt = runtime();
    rt.block_on(async {
        let order = [1, 2, 3, 4];
        let operators = order.map(|id| (id, url(id.into())));
        let connector = Connector::new(rt.handle().clone(), 4, operators).unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        assert!(connector.try_listen_pair(&[1, 1], end).is_err());
        let pair = connector.try_listen_pair(&order, end).unwrap();
        assert_eq!(connector.available_slots(), 0);
        assert!(matches!(
            connector.try_listen_pair(&order, end),
            Err(e) if e.kind() == ErrorKind::WouldBlock
        ));
        drop(pair);
        assert_eq!(connector.available_slots(), 4);

        let until = Instant::now() + Duration::from_millis(50);
        let late = connector.try_listen_pair(&order, until).unwrap();
        tokio::time::sleep_until(until.into()).await;
        assert_eq!(kind(late.await), ErrorKind::TimedOut);
        assert_eq!(connector.available_slots(), 4);
        connector.close(end).await.unwrap();
    });
}

#[test]
fn canceling_an_unpolled_dial_returns_its_slot() {
    let rt = runtime();
    rt.block_on(async {
        let connector = Connector::new(rt.handle().clone(), 1, [(1, url(1))]).unwrap();
        let end = Instant::now() + Duration::from_secs(1);
        let peer = route(1);
        let first = connector.try_connect(peer, end).unwrap();
        assert_eq!(connector.available_slots(), 0);
        assert!(matches!(
            connector.try_connect(peer, end),
            Err(e) if e.kind() == ErrorKind::WouldBlock
        ));
        drop(first);
        assert_eq!(connector.available_slots(), 1);
        drop(connector.try_connect(peer, end).unwrap());
        connector.close(end).await.unwrap();
    });
}

#[test]
fn validate_both_routes_before_dialing() {
    let rt = runtime();
    let [a, b] = [route(1), route(2)];
    let connector = Connector::new(rt.handle().clone(), 2, [(1, url(1)), (2, url(2))]).unwrap();
    assert!(connector.approves([a, b]));
    assert!(!connector.approves([a, route(3)]));
    assert!(!connector.approves([a, route(1)]));
    assert!(!connector.approves([
        a,
        RelayRoute {
            endpoint: a.endpoint,
            ..b
        }
    ]));
    assert!(!connector.approves([
        a,
        RelayRoute {
            endpoint: [0; 32],
            ..b
        }
    ]));
    let empty = Connector::new(rt.handle().clone(), 2, []).unwrap();
    assert!(!empty.approves([a, b]));
    rt.block_on(async {
        let end = Instant::now()+Duration::from_secs(1);
        assert!(matches!(empty.connect(a,end).await, Err(e) if e.kind()==ErrorKind::PermissionDenied));
        assert!(matches!(empty.listen(1,end).await, Err(e) if e.kind()==ErrorKind::PermissionDenied));
        assert!(matches!(connector.connect(a,Instant::now()).await, Err(e) if e.kind()==ErrorKind::TimedOut));
        assert_eq!(connector.pool.slots.available_permits(),2);
    });
}

#[test]
fn close_timeout_never_reopens_admission_or_stops_another_profile() {
    let rt = runtime();
    let make = || Connector::new(rt.handle().clone(), 1, [(1, url(1)), (2, url(2))]).unwrap();
    let (a, b) = (make(), make());
    let routes = [route(1), route(2)];
    rt.block_on(async {
        let lease = a.pool.slots.try_acquire().unwrap();
        let limit = Instant::now() + Duration::from_millis(20);
        assert_eq!(
            a.close(limit).await.unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        drop(lease);
        assert!(!a.approves(routes));
        assert!(b.approves(routes));
        let end = Instant::now() + Duration::from_secs(1);
        assert!(matches!(a.listen(1,end).await, Err(e) if e.kind()==ErrorKind::ConnectionAborted));
        a.close(end).await.unwrap();
        b.close(end).await.unwrap();
    });
}

#[test]
fn validate_every_candidate_and_deadline_before_registration() {
    let rt = runtime();
    let c = Connector::new(
        rt.handle().clone(),
        4,
        [
            (1, url(1)),
            (2, url(2)),
            (3, url(3)),
            (4, url(4)),
            (5, url(5)),
        ],
    )
    .unwrap();
    rt.block_on(async {
        let end = Instant::now() + Duration::from_secs(30);
        for ids in [
            &[][..],
            &[1],
            &[1, 2, 3, 4, 5],
            &[1, 2, 3, 6],
            &[1, 2, 3, 1],
        ] {
            let err = c.listen_pair(ids, end).await.err().unwrap();
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        }
        let late = c.listen_pair(&[1, 2], Instant::now()).await.err().unwrap();
        assert_eq!(late.kind(), ErrorKind::TimedOut);
        assert_eq!(c.pool.slots.available_permits(), 4);
        c.close(end).await.unwrap();
        let closed = c.listen_pair(&[1, 2], end).await.err().unwrap();
        assert_eq!(closed.kind(), ErrorKind::ConnectionAborted);
    });
}

/// Operators that never answer. The system still completes a TCP handshake,
/// so any contact stays visible in the accept queue.
fn silent_operators() -> [TcpListener; 4] {
    std::array::from_fn(|_| {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
    })
}

fn contacted(operators: &[TcpListener]) -> bool {
    operators.iter().any(|socket| socket.accept().is_ok())
}

fn connector(rt: &Runtime, limit: u16, operators: &[TcpListener]) -> Connector {
    let list = operators
        .iter()
        .zip(1..)
        .map(|(socket, number)| (number, url(socket.local_addr().unwrap().port())));
    Connector::new(rt.handle().clone(), limit, list).unwrap()
}

/// Route selection reads only the version, operator numbers and endpoints.
fn invitation(c: &Connector) -> RelayCode {
    let routes = [route(1), route(2)];
    let mut bytes = vec![0; MAX_CODE_BYTES / 2 - 64];
    bytes[..3].copy_from_slice(&[8, 1, 2]);
    bytes.extend(routes.iter().flat_map(|r| r.endpoint));
    let text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    RelayCode::parse(&text, |r| c.approves(r)).unwrap()
}

fn kind<T>(result: io::Result<T>) -> ErrorKind {
    result.err().unwrap().kind()
}

#[test]
fn a_temporary_shortage_contacts_no_operator() {
    let rt = runtime();
    let operators = silent_operators();
    let c = connector(&rt, 4, &operators);
    let code = invitation(&c);
    let free = || c.pool.slots.available_permits();
    rt.block_on(async {
        let end = Instant::now() + Duration::from_secs(10);
        // Two free slots would start a pair but not replace a failed half.
        let held = c.pool.reserve(2).unwrap();
        let result = c.listen_pair(&[1, 2, 3, 4], end).await;
        assert_eq!(kind(result), ErrorKind::WouldBlock);
        assert_eq!(free(), 2);
        let last = c.pool.reserve(1).unwrap();
        assert_eq!(
            kind(c.listen_pair(&[1, 2], end).await),
            ErrorKind::WouldBlock
        );
        assert_eq!(
            kind(c.probe_invitation(&code, end).await),
            ErrorKind::WouldBlock
        );
        assert_eq!(free(), 1);
        // A started endpoint first connects after about 200 ms.
        sleep(Duration::from_millis(500)).await;
        assert!(!contacted(&operators));

        // The same request reaches the operators once the slots are back.
        drop((held, last));
        let end = Instant::now() + Duration::from_secs(2);
        let result = c.listen_pair(&[1, 2, 3, 4], end).await;
        assert_eq!(kind(result), ErrorKind::TimedOut);
        assert!(contacted(&operators));
        c.close(Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(free(), 4);
    });
}

#[test]
fn a_pool_below_the_required_slots_is_never_temporary() {
    let rt = runtime();
    let operators = silent_operators();
    let (small, single) = (connector(&rt, 3, &operators), connector(&rt, 1, &operators));
    let code = invitation(&single);
    rt.block_on(async {
        let end = Instant::now() + Duration::from_secs(1);
        let held = small.pool.reserve(3).unwrap();
        let result = small.listen_pair(&[1, 2, 3, 4], end).await;
        assert_eq!(kind(result), ErrorKind::InvalidInput);
        let result = small.listen_pair(&[1, 2, 3], end).await;
        assert_eq!(kind(result), ErrorKind::WouldBlock);
        drop(held);
        let result = small.listen_pair(&[1, 2, 3, 4], end).await;
        assert_eq!(kind(result), ErrorKind::InvalidInput);
        let result = single.probe_invitation(&code, end).await;
        assert_eq!(kind(result), ErrorKind::InvalidInput);

        // Policy and deadline errors take precedence over capacity.
        let result = single.listen_pair(&[1, 5], end).await;
        assert_eq!(kind(result), ErrorKind::PermissionDenied);
        let now = Instant::now();
        assert_eq!(
            kind(single.listen_pair(&[1, 2], now).await),
            ErrorKind::TimedOut
        );
        assert_eq!(
            kind(single.probe_invitation(&code, now).await),
            ErrorKind::TimedOut
        );
        assert_eq!(small.pool.slots.available_permits(), 3);
        assert_eq!(single.pool.slots.available_permits(), 1);
    });
}

#[test]
fn canceling_a_pair_returns_its_unused_slots_at_once() {
    let rt = runtime();
    let operators = silent_operators();
    let c = connector(&rt, 5, &operators);
    let free = || c.pool.slots.available_permits();
    rt.block_on(async {
        let end = Instant::now() + Duration::from_secs(10);
        let mut pair = Box::pin(c.listen_pair(&[1, 2, 3, 4], end));
        let early = timeout(Duration::from_millis(600), &mut pair).await;
        assert!(early.is_err());
        // Two candidates are registering. Two more slots cover replacements.
        assert_eq!(free(), 1);
        assert_eq!(
            kind(c.listen_pair(&[3, 4], end).await),
            ErrorKind::WouldBlock
        );
        drop(pair);
        assert!(free() >= 3);
        c.close(Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(free(), 5);
    });
}

#[test]
fn a_draining_endpoint_retains_its_slot_after_direct_access_ends() {
    let rt = runtime();
    rt.block_on(async {
        let c = Connector::new(rt.handle().clone(), 1, []).unwrap();
        let slot = c.pool.reserve(1).unwrap().take().unwrap();
        let (release, stalled) = tokio::sync::oneshot::channel();
        let (revoke, revoked) = tokio::sync::oneshot::channel();
        let closing = c.pool.drain(
            slot,
            Duration::from_millis(5),
            async move { stalled.await.is_ok() },
            move || revoke.send(()).unwrap(),
        );
        // A canceled observation drops its join handle before shutdown finishes.
        drop(closing);
        timeout(Duration::from_secs(2), revoked)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c.available_slots(), 0);
        assert!(matches!(c.pool.reserve(1), Err(e) if e.kind() == ErrorKind::WouldBlock));
        let short = Instant::now() + Duration::from_millis(5);
        assert_eq!(
            c.close(short).await.unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        release.send(()).unwrap();
        c.close(Instant::now() + Duration::from_secs(2))
            .await
            .unwrap();
    });
}

#[test]
fn a_completed_shutdown_error_remains_visible() {
    let rt = runtime();
    rt.block_on(async {
        let c = Connector::new(rt.handle().clone(), 1, []).unwrap();
        let slot = c.pool.reserve(1).unwrap().take().unwrap();
        let job = c
            .pool
            .drain(slot, Duration::from_secs(1), async { false }, || {});
        assert!(!job.await.unwrap());
        for _ in 0..2 {
            let end = Instant::now() + Duration::from_secs(1);
            assert_eq!(c.close(end).await.unwrap_err().kind(), ErrorKind::Other);
        }
    });
}
