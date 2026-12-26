use super::*;
use tokio::runtime::{Builder, Runtime};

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
