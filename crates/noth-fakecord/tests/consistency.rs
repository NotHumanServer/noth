//! 操作用 API と Bot の REST が重なっても、panic せず、消えたチャンネルの残骸を作らないこと
use std::sync::Barrier;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use noth_fakecord::control::{self, ChannelCreateRequest, ReactRequest, SendRequest};
use noth_fakecord::rest::{interactions, messages};
use noth_fakecord::state::{
    AppState, INTERACTION_COMMAND, Id, Interaction, InteractionState, World,
};
use serde_json::json;

fn state() -> AppState {
    AppState::new(World::seed())
}

async fn add_channel(st: &AppState, name: &str) -> Id {
    let req = ChannelCreateRequest {
        name: name.into(),
        parent: None,
    };
    let res = control::create_channel(State(st.clone()), Json(req))
        .await
        .unwrap();
    res.0["channel"]["id"].as_str().unwrap().parse().unwrap()
}

async fn say(st: &AppState, channel: Id) -> Id {
    let req = SendRequest {
        channel: channel.to_string(),
        as_user: None,
        content: "hi".into(),
        reply_to: None,
    };
    let res = control::send(State(st.clone()), Json(req)).await.unwrap();
    res.0["message"]["id"].as_str().unwrap().parse().unwrap()
}

fn add_interaction(st: &AppState, channel_id: Id) -> (Id, String) {
    let mut w = st.world();
    let id = w.alloc_id();
    let token = format!("tok{id}");
    let inter = Interaction {
        id,
        token: token.clone(),
        application_id: w.application_id,
        guild_id: w.primary_guild().unwrap().id,
        channel_id,
        user_id: w.find_user("kurazu").unwrap().id,
        kind: INTERACTION_COMMAND,
        data: json!({}),
        message_id: None,
        state: InteractionState::Pending,
        original_message_id: None,
        created_at: noth_fakecord::state::now_rfc3339(),
    };
    w.interactions.insert(id, inter);
    (id, token)
}

fn orphans(st: &AppState) -> usize {
    let w = st.world();
    let gone = |id: &Id| !w.channels.contains_key(id);
    w.messages.values().filter(|m| gone(&m.channel_id)).count()
        + w.channels
            .values()
            .filter(|c| c.parent_id.as_ref().is_some_and(gone))
            .count()
}

fn react_to(message_id: Id) -> Json<ReactRequest> {
    Json(ReactRequest {
        emoji: "👍".into(),
        message_id: Some(message_id),
        channel: None,
        as_user: None,
    })
}

/// 実行元のチャンネルが消えた後の応答は、消えたチャンネルにメッセージを作らず 404 にする
#[tokio::test]
async fn interaction_response_to_a_deleted_channel_is_rejected() {
    let st = state();
    let ch = add_channel(&st, "temp").await;
    let (pending, pending_token) = add_interaction(&st, ch);
    let _ = control::delete_channel(State(st.clone()), Path(ch.to_string()))
        .await
        .unwrap();
    for kind in [4, 5] {
        let res = interactions::interaction_callback(
            State(st.clone()),
            Path((pending, pending_token.clone())),
            Json(json!({"type": kind, "data": {"content": "x"}})),
        )
        .await;
        let (status, body) = res.expect_err("消えたチャンネルには応答できない");
        assert_eq!(
            (status, &body.0["code"]),
            (StatusCode::NOT_FOUND, &json!(10003))
        );
    }
    let res = interactions::create_followup(
        State(st.clone()),
        Path((Id(0), pending_token)),
        Query(interactions::FollowupQuery::default()),
        Json(json!({"content": "x"})),
    )
    .await;
    assert_eq!(res.unwrap_err().0, StatusCode::NOT_FOUND);
    assert_eq!(orphans(&st), 0);
}

/// 複数のスレッドで同時に `f(番号)` を動かす。どれかが panic すればテストも落ちる
fn race<Fut: Future<Output = ()>>(n: usize, f: impl Fn(usize) -> Fut + Sync) {
    let barrier = Barrier::new(n);
    std::thread::scope(|s| {
        for i in 0..n {
            let (f, barrier) = (&f, &barrier);
            s.spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                barrier.wait();
                rt.block_on(f(i));
            });
        }
    });
}

const ROUNDS: usize = 300;

fn block_on<T>(f: impl Future<Output = T>) -> T {
    tokio::runtime::Runtime::new().unwrap().block_on(f)
}

/// チャンネルの削除に `op` を重ねても、panic せず残骸も残らない
fn race_with_delete<Fut: Future<Output = ()>>(op: impl Fn(AppState, Id, Id) -> Fut + Sync) {
    for _ in 0..ROUNDS {
        let st = state();
        let (ch, msg) = block_on(async {
            let ch = add_channel(&st, "temp").await;
            (ch, say(&st, ch).await)
        });
        race(4, |i| {
            let (st, op) = (st.clone(), &op);
            async move {
                if i == 0 {
                    let _ = control::delete_channel(State(st), Path(ch.to_string())).await;
                } else {
                    op(st, ch, msg).await;
                }
            }
        });
        assert_eq!(orphans(&st), 0, "消えたチャンネルの残骸");
    }
}

#[test]
fn react_races_with_delete() {
    race_with_delete(|st, _, msg| async move {
        let _ = control::react(State(st), react_to(msg)).await;
    });
}

#[test]
fn send_races_with_delete() {
    race_with_delete(|st, ch, _| async move {
        let req = SendRequest {
            channel: ch.to_string(),
            as_user: None,
            content: "x".into(),
            reply_to: None,
        };
        let _ = control::send(State(st), Json(req)).await;
    });
}

#[test]
fn thread_create_races_with_delete() {
    race_with_delete(|st, ch, _| async move {
        let req = control::ThreadCreateRequest {
            channel: ch.to_string(),
            name: "t".into(),
            message_id: None,
            as_user: None,
        };
        let _ = control::create_thread(State(st), Json(req)).await;
    });
}

#[test]
fn rename_races_with_delete() {
    race_with_delete(|st, ch, _| async move {
        let req = control::ChannelRenameRequest { name: "n".into() };
        let _ = control::rename_channel(State(st), Path(ch.to_string()), Json(req)).await;
    });
}

#[test]
fn delete_races_with_delete() {
    for _ in 0..ROUNDS {
        let st = state();
        let ch = block_on(async {
            let ch = add_channel(&st, "temp").await;
            for i in 0..5 {
                let req = control::ThreadCreateRequest {
                    channel: ch.to_string(),
                    name: format!("t{i}"),
                    message_id: None,
                    as_user: None,
                };
                let _ = control::create_thread(State(st.clone()), Json(req)).await;
            }
            ch
        });
        race(4, |_| {
            let st = st.clone();
            async move {
                let _ = control::delete_channel(State(st), Path(ch.to_string())).await;
            }
        });
    }
}

#[test]
fn bot_post_races_with_delete() {
    race_with_delete(|st, ch, _| async move {
        messages::create_message(State(st), Path(ch), Json(json!({"content": "x"}))).await;
    });
}

#[test]
fn bot_edit_races_with_delete() {
    race_with_delete(|st, ch, msg| async move {
        messages::edit_message(State(st), Path((ch, msg)), Json(json!({"content": "x"}))).await;
    });
}

#[test]
fn interaction_response_races_with_delete() {
    race_with_delete(|st, ch, _| async move {
        let (id, token) = add_interaction(&st, ch);
        let _ = interactions::interaction_callback(
            State(st),
            Path((id, token)),
            Json(json!({"type": 4, "data": {"content": "x"}})),
        )
        .await;
    });
}

/// 以前の版のスナップショットに残った、チャンネルの無いメッセージでも落ちない
#[tokio::test]
async fn react_to_an_orphan_message_is_not_found() {
    let st = state();
    let general = st.world().find_channel("general").unwrap().id;
    let msg = say(&st, general).await;
    st.world().channels.clear();
    let res = control::react(State(st), react_to(msg)).await;
    assert_eq!(res.unwrap_err().0, StatusCode::NOT_FOUND);
}
