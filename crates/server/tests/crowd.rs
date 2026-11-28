//! Many players at once: a full room acting in the same instant, and many
//! rooms playing in parallel, over real `WebSocket` connections.

mod support;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use serde_json::{Value, json};
use server::clock::FakeClock;
use server::game_socket::Heartbeat;
use server::rooms::manager::RoomLimits;
use server::rooms::state::BIDDING_WINDOW_MS;
use support::ws::{Client, open, recv_within, send, serve};
use support::{CLIENT, Limits, ORIGIN, apps_at, create_room, guest};

/// Generous waits: these tests put many sockets on one machine.
const PATIENCE: Duration = Duration::from_secs(20);

/// Limits loose enough that only the crowd itself is being tested: every
/// player connects from the same test address.
fn roomy() -> Limits {
    Limits {
        guest_starts: 10_000,
        rooms: RoomLimits {
            global: 1_000,
            per_owner: 1_000,
            capacity: 8,
        },
        room_creates: 10_000,
        chats: 1_000,
        actions: 1_000,
        sockets_per_player: 4,
        sockets_per_client: 10_000,
        // The production heartbeat: a client only answers pings while it is
        // being read, and early sockets sit unread while the crowd signs in.
        heartbeat: Heartbeat::default(),
    }
}

struct Server {
    app: Router,
    addr: SocketAddr,
    clock: Arc<FakeClock>,
}

async fn server() -> Server {
    let (mut apps, clock) = apps_at(roomy(), &[SocketAddr::from((CLIENT, 4000))]).await;
    let app = apps.remove(0);
    let addr = serve(app.clone()).await;
    Server { app, addr, clock }
}

struct Player {
    id: String,
    socket: Client,
    /// Who the snapshot already listed when this player joined.
    members: Vec<String>,
}

/// `count` guests named `{prefix}{n}` in a room the first one opens, each
/// connected and past their snapshot.
async fn room_of(server: &Server, prefix: &str, count: usize) -> Vec<Player> {
    let mut guests = Vec::new();
    for n in 0..count {
        guests.push(guest(&server.app, &format!("{prefix}{n}")).await);
    }
    let (owner_cookie, owner_csrf, _) = &guests[0];
    let room = create_room(&server.app, owner_cookie, owner_csrf).await;
    // Everyone connects at once.
    let joins = guests.into_iter().map(|(cookie, _, id)| {
        let room = room.clone();
        let addr = server.addr;
        tokio::spawn(async move {
            let mut socket = open(addr, &room, Some(&cookie), ORIGIN).await.unwrap();
            let snapshot = recv_within(&mut socket, PATIENCE, |_| true).await;
            assert_eq!(snapshot["type"], "snapshot");
            let members = snapshot["room"]["members"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_owned())
                .collect();
            Player {
                id,
                socket,
                members,
            }
        })
    });
    let mut players = Vec::new();
    for join in joins {
        players.push(join.await.unwrap());
    }
    // Everyone sees everyone: the snapshot plus later joins add up to all.
    for player in &mut players {
        let mut seen: HashSet<String> = player.members.iter().cloned().collect();
        seen.insert(player.id.clone());
        while seen.len() < count {
            let joined = recv_within(&mut player.socket, PATIENCE, |m| m["type"] == "joined").await;
            seen.insert(joined["player"]["id"].as_str().unwrap().to_owned());
        }
    }
    players
}

/// The next `count` messages of type `kind` this player receives.
async fn collect(player: &mut Player, kind: &str, count: usize) -> Vec<Value> {
    let mut found = Vec::new();
    while found.len() < count {
        found.push(recv_within(&mut player.socket, PATIENCE, |m| m["type"] == kind).await);
    }
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_room_acting_at_once_sees_one_order() {
    let server = server().await;
    let mut players = room_of(&server, "Crowd", 8).await;

    send(&mut players[0].socket, json!({ "type": "start" })).await;
    for player in &mut players {
        collect(player, "round_started", 1).await;
    }

    // All eight bid in the same instant, then each sends a burst of chat.
    let ids: Vec<String> = players.iter().map(|p| p.id.clone()).collect();
    let mut handles = Vec::new();
    for (n, mut player) in players.into_iter().enumerate() {
        handles.push(tokio::spawn(async move {
            send(
                &mut player.socket,
                json!({ "type": "bid", "moves": 10 + n }),
            )
            .await;
            for line in 0..3 {
                send(
                    &mut player.socket,
                    json!({ "type": "chat", "text": format!("{n}-{line}") }),
                )
                .await;
            }
            // Bids and chat arrive interleaved: sort them as they come.
            let (mut bids, mut chat) = (Vec::new(), Vec::new());
            while bids.len() < 8 || chat.len() < 24 {
                let message = recv_within(&mut player.socket, PATIENCE, |m| {
                    m["type"] == "bid_placed" || m["type"] == "chat"
                })
                .await;
                if message["type"] == "chat" {
                    chat.push(message);
                } else {
                    bids.push(message);
                }
            }
            (player, bids, chat)
        }));
    }
    let mut seen = Vec::new();
    for handle in handles {
        seen.push(handle.await.unwrap());
    }

    // Every player saw every bid and chat line, in the same order.
    let (_, first_bids, first_chat) = &seen[0];
    let bidders: HashSet<&str> = first_bids
        .iter()
        .map(|b| b["player"].as_str().unwrap())
        .collect();
    assert_eq!(bidders, ids.iter().map(String::as_str).collect());
    for (_, bids, chat) in &seen {
        assert_eq!(bids, first_bids, "same bid order for everyone");
        assert_eq!(chat, first_chat, "same chat order for everyone");
    }
    // Each player's own chat lines kept their order.
    for n in 0..8 {
        let mine: Vec<&str> = first_chat
            .iter()
            .filter_map(|c| c["text"].as_str())
            .filter(|t| t.starts_with(&format!("{n}-")))
            .collect();
        assert_eq!(mine, [format!("{n}-0"), format!("{n}-1"), format!("{n}-2")]);
    }

    // The lowest bid (10 moves, the first player) demonstrates, for all.
    server.clock.advance(BIDDING_WINDOW_MS);
    for (player, _, _) in &mut seen {
        let demo = collect(player, "demonstration_started", 1).await.remove(0);
        assert_eq!(demo["player"], ids[0].as_str());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_rooms_play_in_parallel_without_crossing() {
    const ROOMS: usize = 50;
    const SEATS: usize = 4;
    let server = Arc::new(server().await);
    let started = Instant::now();

    let mut rooms = Vec::new();
    for r in 0..ROOMS {
        let server = server.clone();
        rooms.push(tokio::spawn(async move {
            let mut players = room_of(&server, &format!("R{r}p"), SEATS).await;
            let ids: HashSet<String> = players.iter().map(|p| p.id.clone()).collect();
            send(&mut players[0].socket, json!({ "type": "start" })).await;
            for player in &mut players {
                collect(player, "round_started", 1).await;
            }
            for (n, player) in players.iter_mut().enumerate() {
                send(&mut player.socket, json!({ "type": "bid", "moves": 5 + n })).await;
            }
            // Each player sees exactly this room's four bids.
            for player in &mut players {
                let bids = collect(player, "bid_placed", SEATS).await;
                let bidders: HashSet<String> = bids
                    .iter()
                    .map(|b| b["player"].as_str().unwrap().to_owned())
                    .collect();
                assert_eq!(bidders, ids, "room {r} saw only its own players");
            }
            // Chat stays in the room too.
            for player in &mut players {
                send(
                    &mut player.socket,
                    json!({ "type": "chat", "text": format!("room {r}") }),
                )
                .await;
            }
            for player in &mut players {
                for line in collect(player, "chat", SEATS).await {
                    assert_eq!(line["text"], format!("room {r}"));
                }
            }
            players
        }));
    }
    let mut sockets = 0;
    for room in rooms {
        sockets += room.await.unwrap().len();
    }
    assert_eq!(sockets, ROOMS * SEATS);
    eprintln!(
        "{ROOMS} rooms, {sockets} players: joined, started and bid in {:?}",
        started.elapsed()
    );
}
