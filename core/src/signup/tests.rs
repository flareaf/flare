//! Signup choices against disposable loopback cells, including a restart
//! before key creation (docs/guidelines/app.md F3, F5, F7; ARCHITECTURE.md D9).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::fs;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::{FILE, MAX_ROSTER_BYTES, server_name};
use crate::net::CellAddr;
use crate::outcome::{AccountState, CheckHandle, CreateKeys, Publish, SignupServer, UseServer};
use crate::support::{Cell, Device};
use crate::vault::Vault;

fn default_server() -> SignupServer {
    SignupServer::Ok {
        server: "test.server".to_owned(),
        default_server: "test.server".to_owned(),
        chosen: false,
    }
}

fn loopback(port: u16) -> CellAddr {
    CellAddr {
        host: format!("localhost:{port}"),
        base: format!("http://127.0.0.1:{port}"),
    }
}

fn closed() -> CellAddr {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    loopback(listener.local_addr().unwrap().port())
}

async fn front_door() -> (CellAddr, TcpListener) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    (loopback(listener.local_addr().unwrap().port()), listener)
}

async fn receive_probe(listener: TcpListener) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(line, "GET /v1/cell HTTP/1.1\r\n");
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    stream
}

async fn describe(socket: &mut TcpStream, cell: &Cell) {
    let body = serde_json::json!({
        "host": cell.addr.host,
        "server": "chosen.test",
        "cells": [{"host": cell.addr.host}],
    })
    .to_string();
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn chosen_cell_survives_restart_before_keys_and_becomes_the_account_home() {
    let default = Cell::start_with(&[("FLARE_SERVER", "test.server")]).await;
    let other = Cell::start_with(&[("FLARE_SERVER", "chosen.test")]).await;
    let device = Device::new(&default.addr);
    let open = || {
        device
            .open()
            .0
            .with_test_cells([default.port, other.port])
            .unwrap()
    };
    let core = open();
    let (front, listener) = front_door().await;
    let answer = async {
        let mut socket = receive_probe(listener).await;
        describe(&mut socket, &other).await;
    };
    let (chosen, ()) = tokio::join!(core.choose_server(Some(front)), answer);
    assert_eq!(
        chosen,
        UseServer::Chosen {
            server: "chosen.test".to_owned(),
            cell: other.addr.host.clone(),
        }
    );
    drop(core);
    assert_eq!(
        Device::new(&default.addr).open().0.signup_server().await,
        default_server()
    );

    let core = open();
    assert_eq!(
        core.signup_server().await,
        SignupServer::Ok {
            server: "chosen.test".to_owned(),
            default_server: "test.server".to_owned(),
            chosen: true,
        }
    );
    assert_eq!(core.account().await, AccountState::None);
    assert_eq!(core.create_keys("Ann").await, CreateKeys::Created);
    assert!(matches!(
        core.account().await,
        AccountState::Unpublished { server, .. } if server == "chosen.test"
    ));
    assert_eq!(core.use_server("").await, UseServer::AccountExists);
    drop(core);

    // Even a different, valid choice on disk cannot move a saved account.
    fs::write(
        device.dir.path().join(FILE),
        r#"{"cell":"unrelated.test","server":"unrelated.test"}"#,
    )
    .unwrap();
    let core = open();
    assert!(matches!(
        core.publish().await,
        Publish::Ready { me } if me.server == "chosen.test"
    ));
    assert_eq!(core.published_cell().await, Some(other.addr.clone()));
    // The handle preview asks the account's directory, not the saved choice.
    assert_eq!(core.check_handle("ann").await, CheckHandle::Free);
}

#[tokio::test]
async fn key_creation_waits_for_a_choice_in_flight() {
    let default = closed();
    let other = Cell::start_with(&[("FLARE_SERVER", "chosen.test")]).await;
    let device = Device::new(&default);
    let core = device.open().0.with_test_cells([other.port; 2]).unwrap();
    let (front, listener) = front_door().await;
    let create = async {
        let mut socket = receive_probe(listener).await;
        // While the probe is held at the front door, creation must not finish.
        let mut create = std::pin::pin!(core.create_keys("Ann"));
        assert!(
            timeout(Duration::from_millis(100), &mut create)
                .await
                .is_err()
        );
        describe(&mut socket, &other).await;
        create.await
    };
    let (choice, created) = tokio::join!(core.choose_server(Some(front)), create);
    assert!(matches!(choice, UseServer::Chosen { .. }));
    assert_eq!(created, CreateKeys::Created);
    assert!(matches!(
        core.publish().await,
        Publish::Ready { me } if me.server == "chosen.test"
    ));
}

#[tokio::test]
async fn interrupted_key_creation_also_prevents_a_change() {
    let device = Device::new(&closed());
    let core = device.open().0;
    let writer = core.try_writer().await.unwrap();
    core.write_vault(&Vault::generate(), &writer).await.unwrap();
    drop(writer);
    assert_eq!(core.use_server("").await, UseServer::AccountExists);
    assert_eq!(
        core.choose_server(Some(closed())).await,
        UseServer::AccountExists
    );
}

#[tokio::test]
async fn bad_probes_do_not_replace_the_build_server() {
    let device = Device::new(&closed());
    let core = device.open().0;
    let (addr, listener) = front_door().await;
    let lose_answer = async {
        drop(receive_probe(listener).await);
    };
    let (outcome, ()) = tokio::join!(core.choose_server(Some(addr)), lose_answer);
    assert_eq!(outcome, UseServer::Unreachable);
    let large_response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
        MAX_ROSTER_BYTES + 1
    );
    let redirect = "HTTP/1.1 302 Found\r\nLocation: /v1/cell\r\nContent-Length: 0\r\n\r\n";
    for reply in [large_response.as_str(), redirect] {
        let (addr, listener) = front_door().await;
        let answer = async {
            let mut socket = receive_probe(listener).await;
            socket.write_all(reply.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(core.choose_server(Some(addr)), answer);
        assert_eq!(result, UseServer::NotAServer);
    }
    assert_eq!(core.signup_server().await, default_server());
}

#[tokio::test]
async fn a_failed_atomic_save_is_not_published() {
    let default = closed();
    let other = Cell::start().await;
    let device = Device::new(&default);
    let core = device.open().0.with_test_cells([other.port; 2]).unwrap();
    fs::create_dir(device.dir.path().join(FILE)).unwrap();
    assert_eq!(
        core.choose_server(Some(other.addr.clone())).await,
        UseServer::Failed
    );
    assert_eq!(core.signup_server().await, default_server());
    drop(core);
    assert_eq!(device.open().0.signup_server().await, default_server());
}

#[tokio::test]
async fn the_build_name_resets_the_choice_and_malformed_files_are_ignored() {
    let default = closed();
    let device = Device::new(&default);
    let path = device.dir.path().join(FILE);
    fs::write(
        &path,
        r#"{"cell":"cell.chosen.test","server":"chosen.test"}"#,
    )
    .unwrap();
    let core = device.open().0;
    assert!(matches!(
        core.signup_server().await,
        SignupServer::Ok { chosen: true, .. }
    ));
    assert_eq!(
        core.use_server(" Test.SERVER ").await,
        UseServer::Chosen {
            server: "test.server".to_owned(),
            cell: default.host.clone(),
        }
    );
    assert_eq!(core.signup_server().await, default_server());
    drop(core);
    assert_eq!(device.open().0.signup_server().await, default_server());

    for malformed in [
        "{",
        r#"{"cell":"http://cell.chosen.test","server":"chosen.test"}"#,
        r#"{"cell":"cell.chosen.test","server":"chosen.test","base":"http://127.0.0.1:9"}"#,
    ] {
        fs::write(&path, malformed).unwrap();
        assert_eq!(device.open().0.signup_server().await, default_server());
    }
}

#[tokio::test]
async fn invalid_typed_names_are_not_sent_to_the_network() {
    let device = Device::new(&closed());
    let core = device.open().0;
    for invalid in [
        "  ",
        "localhost:4181",
        "127.0.0.1",
        "http://chat.test",
        "https://",
        "chat.test/v1/cell",
        "user@chat.test",
        "chat.test?server=other.test",
        "chat.test:0",
        "chat.test:65536",
        "a..test",
        "-a.test",
        "a-.test",
        "ex ample.test",
        "chat.test\\elsewhere",
    ] {
        assert_eq!(
            core.use_server(invalid).await,
            UseServer::InvalidName,
            "{invalid}"
        );
    }
    assert!(!server_name(&format!("{}.test", "a".repeat(64))));
    assert!(server_name("flareaf.com"));
    assert!(server_name("chat.example.org:8443"));
}
