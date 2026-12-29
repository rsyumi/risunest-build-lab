//! Auxiliary requests made while no character or no conversation is open.

use super::*;
use crate::native_generation::{aux_request::Request, ollama_decode::Cancellation};
use crate::persistent_store::generation::preparation_tests::{database, stored};

#[tokio::test]
async fn stop_strings_render_without_an_open_conversation() {
    let unselected = json!(["END", "Synthetic user:\n", "{{char}}:", "|null", "high"]);
    let mut without_chat = unselected.clone();
    without_chat[2] = json!("Synthetic character:");
    without_chat[3] = json!("{{lastmessage}}|null");
    for (character, stops) in [(None, unselected), (Some("character"), without_chat)] {
        let server = serve(vec![Reply::Respond { status: "200 OK",
            body: serde_json::to_vec(&json!({"choices":[{"text":"La marea."}]})).unwrap() }]).await;
        let (_directory, mut store, intent) = stored(&database(&json!({
            "root":{"requestRetrys":0,"globalChatVariables":{"toggle_tide":"high"}},
            "preset":{"subModel":"ooba","textgenWebUIBlockingURL":format!("{}/api", server.origin),"instructChatTemplate":"chatml","localStopStrings":
                ["END","{{user}}:\\n","{{char}}:","{{lastmessage}}|{{getvar::mood}}","{{getglobalvar::toggle_tide}}"]}
        })));
        let request: Request = serde_json::from_value(json!({
            "requestId":"unselected","mode":"translate","expectedRevision":intent.target.expected_revision,
            "messages":[{"role":"user","content":"The tide rose."}],"options":{"useStreaming":false,"noMultiGen":true},
            "characterId":character,"host":{"timeZone":{"transitions":[[0,0]],"end":1000},"regexExcluded":false}
        })).unwrap();
        let prepared = request.capture(&mut store, USER_AGENT).unwrap()
            .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
        let response = serde_json::to_value(prepared.execute(&Cancellation::new(), None).await).unwrap();
        assert_eq!((&response["type"], &response["result"]), (&json!("success"), &json!("La marea.")), "{response}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["stop"], stops);
    }
}
