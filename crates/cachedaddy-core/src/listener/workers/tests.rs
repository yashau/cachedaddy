use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::Workers;

/// `n` accepted connections, each with the client's end, from a listener on loopback.
async fn pairs(n: usize) -> Vec<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut pairs = Vec::new();
    for _ in 0..n {
        let client = TcpStream::connect(address).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        pairs.push((server, client));
    }
    pairs
}

/// Serves `server` on `workers` until its client closes, reporting the worker's thread name.
fn serve(workers: &Workers, server: TcpStream, threads: &mpsc::UnboundedSender<String>) {
    let threads = threads.clone();
    workers.spawn(server, move |mut stream| async move {
        let name = std::thread::current().name().unwrap_or_default().to_owned();
        let _ = threads.send(name);
        let mut byte = [0; 1];
        let _ = stream.read(&mut byte).await;
    });
}

async fn settle(workers: &Workers, open: usize) {
    for _ in 0..500 {
        if workers.loads().iter().sum::<usize>() == open {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{open} connections never settled: {:?}", workers.loads());
}

#[tokio::test]
async fn connections_go_to_the_least_loaded_worker_and_run_on_its_thread() {
    let workers = Workers::start_n(3).unwrap();
    assert_eq!(workers.len(), 3);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut clients = Vec::new();
    for (server, client) in pairs(6).await {
        serve(&workers, server, &tx);
        clients.push(client);
    }
    settle(&workers, 6).await;
    assert_eq!(workers.loads(), vec![2, 2, 2]);
    let mut names = Vec::new();
    for _ in 0..6 {
        names.push(rx.recv().await.unwrap());
    }
    names.sort();
    assert_eq!(
        names,
        ["conn-0", "conn-0", "conn-1", "conn-1", "conn-2", "conn-2"]
    );

    // Two close on whichever workers held them; the next two fill those workers up again.
    drop(clients.drain(..2));
    settle(&workers, 4).await;
    for (server, client) in pairs(2).await {
        serve(&workers, server, &tx);
        clients.push(client);
    }
    settle(&workers, 6).await;
    assert_eq!(workers.loads(), vec![2, 2, 2]);
    workers.stop();
}

#[tokio::test]
async fn a_stop_drops_what_still_runs_on_the_workers_and_ends_their_threads() {
    let workers = Workers::start_n(2).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut clients = Vec::new();
    for (server, client) in pairs(2).await {
        serve(&workers, server, &tx);
        clients.push(client);
    }
    settle(&workers, 2).await;
    // On a thread of its own, so that a stop that never ends fails the test rather than hangs it.
    let (stopped, done) = std::sync::mpsc::channel();
    let stopping = Arc::clone(&workers);
    std::thread::spawn(move || {
        stopping.stop();
        let _ = stopped.send(());
    });
    done.recv_timeout(Duration::from_secs(5))
        .expect("the workers stop");
    // The connections' tasks were dropped, their load with them, and their sockets closed.
    assert_eq!(workers.loads(), vec![0, 0]);
    for mut client in clients {
        let mut byte = [0; 1];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0);
    }
    while rx.try_recv().is_ok() {}
    workers.stop();
}
