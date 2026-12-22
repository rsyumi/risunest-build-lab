//! CBS and regex scripts on a reply.

use super::*;

#[tokio::test]
async fn a_rule_with_an_unevaluable_pattern_is_left_out_of_the_send() {
    use std::sync::atomic::Ordering;
    for streaming in [false, true] {
        let terminal = Arc::new(Notify::new());
        let server = serve(vec![if streaming {
            Reply::Stream(vec![
                (stream_line(&json!({"message":{"content":"Seed"},"done":false})), None),
                (stream_line(&json!({"message":{"content":"."},"done":true})), Some(terminal.clone())),
            ])
        } else { reply(r#""Seed.""#, None) }]).await;
        // The reservation captured no viewport, so nothing can give this pattern its value.
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":streaming},"character":{"customscript":[
            {"type":"editoutput","in":"{{screenwidth}}","out":"replaced","ableFlag":true,"flag":"g<cbs>"},
            output_rule("Seed", "Grown")
        ]}}));
        let notices = Arc::new(AtomicUsize::new(0));
        let seen = notices.clone();
        harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        if streaming {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            assert_eq!(&*live_text(&live).await, "Grown");
            terminal.notify_one();
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution, "Grown.");
        assert_eq!(notices.load(Ordering::SeqCst), 1, "streaming={streaming}");
    }
}
