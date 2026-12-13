use crate::state::Store;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{sync::mpsc::Sender, time::sleep};

#[derive(Clone)]
pub struct Telegram {
    client: reqwest::Client,
    base: String,
    pub(crate) store: Arc<Store>,
}

// Ошибки reqwest содержат URL с токеном. Сохраняем только безопасные поля.
#[derive(Default)]
struct Failure {
    code: u16,
    retry_after: u64,
    inaccessible: bool,
}

impl Failure {
    fn pause(&self, failures: u32) -> Duration {
        match self.code {
            429 => Duration::from_secs(self.retry_after.min(120) + 1),
            409 => Duration::from_secs(30),
            401 => Duration::from_secs(60),
            _ => Duration::from_millis((1500_u64 << failures.saturating_sub(1).min(6)).min(60_000)),
        }
    }
}

impl Telegram {
    pub fn new(client: reqwest::Client, token: String, store: Arc<Store>) -> Self {
        Self {
            client,
            base: format!("https://api.telegram.org/bot{token}"),
            store,
        }
    }

    async fn request(&self, method: &str, payload: &Value) -> Result<Value, Failure> {
        let timeout = if method == "getUpdates" { 55 } else { 25 };
        let response = self
            .client
            .post(format!("{}/{method}", self.base))
            .timeout(Duration::from_secs(timeout))
            .json(payload)
            .send()
            .await
            .map_err(|_| Failure::default())?;
        let status = response.status();
        let mut body = response.json::<Value>().await.unwrap_or_default();
        if status.is_success() && body["ok"] == true && !body["result"].is_null() {
            return Ok(body["result"].take());
        }
        let code = if status.is_success() {
            body["error_code"]
                .as_u64()
                .and_then(|n| n.try_into().ok())
                .unwrap_or_default()
        } else {
            status.as_u16()
        };
        let reason = body["description"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        Err(Failure {
            code,
            retry_after: body["parameters"]["retry_after"].as_u64().unwrap_or(5),
            // Сетевой фильтр тоже может вернуть HTTP 403. Отключаем подписку
            // только при явном отказе самого Telegram.
            inaccessible: body["ok"] == false
                && (body["error_code"] == 403
                    || ["kicked", "deactivated", "chat not found"]
                        .iter()
                        .any(|s| reason.contains(s))),
        })
    }

    pub async fn check(&self) -> anyhow::Result<()> {
        self.request("getMe", &json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("Telegram getMe ({})", e.code))?;
        Ok(())
    }

    pub async fn admin(&self, chat: &str, user: i64) -> bool {
        let payload = json!({"chat_id":chat, "user_id":user});
        match self.request("getChatMember", &payload).await {
            Ok(member) => matches!(member["status"].as_str(), Some("creator" | "administrator")),
            Err(_) => false,
        }
    }

    async fn deliver(
        &self,
        chat: &str,
        method: &str,
        mut payload: Value,
        optional: &str,
    ) -> Option<i64> {
        payload["chat_id"] = json!(chat);
        let mut failures = 0;
        loop {
            let err = match self.request(method, &payload).await {
                Ok(result) => return result["message_id"].as_i64(),
                Err(err) => err,
            };
            if err.inaccessible {
                self.store.disable(chat);
                return None;
            }
            // Повтор без Markdown или ссылки на уже удалённый анонс.
            if err.code == 400 && payload.as_object_mut()?.remove(optional).is_some() {
                continue;
            }
            failures += 1;
            if failures >= 3 || !matches!(err.code, 0 | 429 | 500..=599) {
                eprintln!("Telegram {method} ({})", err.code);
                return None;
            }
            let delay = if err.code == 429 {
                err.retry_after.min(60) + 1
            } else {
                2 * failures
            };
            sleep(Duration::from_secs(delay)).await;
        }
    }

    pub async fn send(&self, chat: &str, text: &str) -> Option<i64> {
        // Названия команд из команд и API могут содержать разметку ссылок.
        let mut payload = json!({"text": text});
        if !text.contains("](") {
            payload["parse_mode"] = json!("Markdown");
        }
        self.deliver(chat, "sendMessage", payload, "parse_mode")
            .await
    }

    pub async fn poll(&self, chat: &str, question: &str, reply: Option<i64>) -> Option<i64> {
        let mut payload = json!({
            "question":question.chars().take(300).collect::<String>(),
            "options":[{"text":"Буду"},{"text":"Не буду"},{"text":"Под вопросом"}],
            "is_anonymous":false,
            "allows_multiple_answers":false,
        });
        if let Some(id) = reply {
            payload["reply_parameters"] = json!({"message_id":id});
        }
        self.deliver(chat, "sendPoll", payload, "reply_parameters")
            .await
    }

    pub fn delete_later(&self, chat: &str, mut ids: Vec<i64>) {
        ids.retain(|&id| id > 0);
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return;
        }
        let tg = self.clone();
        let chat = chat.to_owned();
        tokio::spawn(async move {
            sleep(Duration::from_millis(1500)).await;
            let payload = json!({"chat_id":chat,"message_ids":ids});
            if tg.request("deleteMessages", &payload).await.is_err() {
                for id in ids {
                    let _ = tg
                        .request("deleteMessage", &json!({"chat_id":chat,"message_id":id}))
                        .await;
                }
            }
        });
    }

    pub async fn listen(&self, tx: Sender<Value>) -> anyhow::Result<()> {
        let mut offset = 0_u64;
        let mut failures = 0_u32;
        let mut remove_webhook = true;
        let mut connected = false;
        loop {
            let (method, payload) = if remove_webhook {
                ("deleteWebhook", json!({"drop_pending_updates":false}))
            } else {
                (
                    "getUpdates",
                    json!({"offset":offset,"timeout":30,"allowed_updates":["message","channel_post"]}),
                )
            };
            let err = match self.request(method, &payload).await {
                Ok(_) if remove_webhook => {
                    remove_webhook = false;
                    continue;
                }
                Ok(Value::Array(updates)) => {
                    if !connected || failures >= 3 {
                        println!("Telegram getUpdates подключён");
                    }
                    connected = true;
                    failures = 0;
                    for mut update in updates {
                        let Some(id) = update["update_id"].as_u64() else {
                            continue;
                        };
                        if id < offset {
                            continue;
                        }
                        let key = if update["message"].is_object() {
                            "message"
                        } else {
                            "channel_post"
                        };
                        if update[key]["text"]
                            .as_str()
                            .is_some_and(|text| text.trim_start().starts_with('/'))
                        {
                            tx.send(update[key].take())
                                .await
                                .map_err(|_| anyhow::anyhow!("Очередь команд закрыта"))?;
                        }
                        offset = id.saturating_add(1);
                    }
                    continue;
                }
                Ok(_) => Failure::default(),
                Err(err) => err,
            };
            failures = failures.saturating_add(1);
            let pause = err.pause(failures);
            if failures >= 3 || matches!(err.code, 401 | 409 | 429) {
                eprintln!(
                    "Telegram {method} ({}), повтор через {} с",
                    err.code,
                    pause.as_secs()
                );
            }
            sleep(pause).await;
        }
    }
}
