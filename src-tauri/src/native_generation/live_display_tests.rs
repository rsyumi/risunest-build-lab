//! Display scripts and plugins on a reply in progress.

use super::*;
use crate::{render_display::tests::DeliveredPage, render_display_cbs::history::StoreAccess};

/// The listeners run beside the send, over the stored messages. One that does not end holds back neither the send nor the stored reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_streaming_reply_runs_its_display_listeners_beside_the_send() {
    let code = "listenEdit('editDisplay', function(id, value) if getChatVar(id, 'held') == 'yes' then while true do end end
        return value .. '|' .. getChatLength(id) .. '|' .. getChat(id, 0).data .. '|' .. getChat(id, -1).data end)";
    for continues in [false, true] {
        let first = json!({"message":{"content":"Once upon a"},"done":false}).to_string() + "\n";
        let server = loopback::serve_split("200 OK", &(reply(json!(" time.")) + "\n"), true, None, Some(first)).await;
        let messages = json!([{"role":"user","data":"Hi.","chatId":"one"}, {"role":"char","data":"Then: ","chatId":"two"}]);
        let harness = setup_character(&server.origin, json!({"useStreaming":true}), Some(messages), json!({"triggerscript":[
            {"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}
        ]}));
        let mut request = harness.reserve_request();
        request["host"] = page_host(false);
        if continues { request["intent"] = json!({"kind":"continue"}); }
        let Reservation::Ticket { ticket, .. } = harness.reserve_request_value(request).await.unwrap() else { panic!("expected a ticket") };
        let execute = spawn_execute(&harness, &ticket);
        // There is no stream before the request is on its way.
        server.requested(1).await;
        let (mut have, mut text) = (0_u64, String::new());
        while !text.ends_with("Once upon a") {
            let update = bounded(commands::stream(harness.handle(), ticket.clone(), Some(have.into()), Some(25_000), None)).await.unwrap();
            let update = serde_json::to_value(update).unwrap();
            assert_eq!(update["closed"], false, "{update}");
            have = update["sequence"].as_str().unwrap().parse().unwrap();
            text.truncate(update["keep"].as_u64().unwrap() as usize);
            text.push_str(update["append"].as_str().unwrap());
        }
        let index = if continues { 1 } else { 2 };
        let app = harness.handle();
        let access: StoreAccess = std::sync::Arc::new(move |read| with_store_mut(app.state::<PersistentStoreState>(), |store| Ok(read(store)))?);
        let status = harness.status(&ticket).await;
        let page = DeliveredPage::new(access, json!({"characterId":"character", "conversationId":"conversation", "presetId":"preset-a",
            "chatId":status.continued_message_id.unwrap_or(status.message_id), "revision":harness.revision(), "nativeHistory":{"edits":[]}, "totalMessages":2, "index":index,
            "live":{"ticket":ticket, "sequence":have.to_string(), "replaceTail":continues}}));
        let session = page.start().await;
        let shown = bounded(page.run_scripts(session, json!({}))).await;
        assert_eq!(shown["step"]["value"]["text"], format!("{text}|{}|Hi.|{text}", index + 1), "{shown}");
        let part = bounded(page.display_text("One part.")).await;
        assert_eq!(part["step"]["value"]["text"], format!("One part.|{}|Hi.|{text}", index + 1), "{part}");

        let session = page.start().await;
        let held = tokio::spawn({ let page = page.clone(); async move { page.run_scripts(session, json!({"$held":"yes"})).await } });
        server.release();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
        bounded(execute).await.unwrap().unwrap();
        assert_eq!(harness.messages().last().unwrap()["data"], format!("{text} time."));
        assert!(!held.is_finished(), "the listener ended before the send");
        page.cancel(session);
        assert_eq!(bounded(held).await.unwrap(), json!({"failed":"budget"}));
    }
}
