//! Private Golem pipe. Each JSON string is one conversational turn.
//! Neither slash commands nor permissions are interpreted here.
use super::*;
use std::io::BufRead;

pub(super) fn run<T: Trace>(
    chat: &mut Conversation,
    log: &mut Journal<T>,
    server: &mut adapt::Runtime,
    root: Option<&Path>,
) -> Result<()> {
    println!("{}", json!({"ready":1,"terms":log.mind().terms().len()}));
    for raw in io::stdin().lock().lines() {
        let raw = raw.map_err(|e| e.to_string())?;
        let text: String = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let revision = log.mind().revision();
        let reply = if text.trim().is_empty() || text.chars().count() > 2500 {
            Err("Please send between 1 and 2500 characters.".into())
        } else {
            chat.respond(server, log, root, text.trim(), None)
        };
        let packet = match reply {
            Ok(mut text) => {
                for t in log.mind().terms().iter().filter(|t| t.id > revision) {
                    text.push_str(&format!(
                        "\n\nDefinition #{}  {} = {}",
                        t.id,
                        line(&t.term),
                        line(&t.meaning)
                    ));
                }
                json!({"text":text})
            }
            Err(e) => json!({"error":clean(&e)}),
        };
        println!("{packet}");
    }
    Ok(())
}
