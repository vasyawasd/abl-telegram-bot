mod abl;
mod scout;
mod state;
mod telegram;

use abl::{Abl, Game};
use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use state::{Delivery, Store};
use std::env;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use telegram::Telegram;
use tokio::{sync::mpsc, task::JoinSet, time::sleep};

const CHECK_INTERVAL: Duration = Duration::from_secs(10);
const NETWORK_ERROR: &str = "⚠️ Не удалось получить данные о расписании ABL. Попробуйте позже.";

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(4)
        .build()?)
}

fn team_name(input: &str) -> &str {
    let name = input.trim();
    if let Some((team, _)) = name.split_once('|') {
        return team.trim();
    }
    if name.ends_with([')', ']']) {
        if let Some((team, _)) = name.rsplit_once(['(', '[']) {
            if !team.trim().is_empty() {
                return team.trim();
            }
        }
    }
    name
}

fn parse(text: &str) -> Option<(String, &str)> {
    let text = text.trim();
    if !text.starts_with('/') {
        return None;
    }
    let (cmd, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let cmd = cmd.split('@').next()?.to_lowercase();
    Some((cmd, args.trim()))
}

fn help(kind: &str, team: Option<&str>, default: &str) -> String {
    let intro = if kind == "private" {
        format!(
            "👋 Привет! Я бот для мониторинга расписания лиги ABL.\n🏀 Команда: *{}*",
            team.unwrap_or(default)
        )
    } else if let Some(name) = team {
        format!("🏀 Этот чат настроен на команду: *{name}*.")
    } else {
        format!("👋 В этой группе пока не настроена отдельная команда. По умолчанию — *{default}*.")
    };
    format!(
        "{intro}\n\n\
        • `/game` — ближайшая игра, зал и цвет формы.\n\
        • `/game Команда` — игра любой команды лиги.\n\
        • `/schedule` — календарь матчей.\n\
        • `/scout` или `/скаут` — разбор ближайшего соперника.\n\
        • `/scout Команда` — статистика указанной команды.\n\n\
        Для администраторов группы\n\
        • `/poll` — опрос на ближайшую игру.\n\
        • `/set Название команды` — включить анонсы и опросы.\n\
        • `/unset` — отключить рассылку."
    )
}

async fn handle(tg: &Telegram, abl: &Abl, default: &str, msg: &Value) -> Result<()> {
    let Some((cmd, args)) = msg["text"].as_str().and_then(parse) else {
        return Ok(());
    };
    let Some(id) = msg["chat"]["id"].as_i64() else {
        return Ok(());
    };
    let chat = id.to_string();
    let kind = msg["chat"]["type"].as_str().unwrap_or_default();
    let message_id = msg["message_id"].as_i64();
    let cmd = cmd.as_str();
    let poll = matches!(cmd, "/poll" | "/опрос");
    if (poll || matches!(cmd, "/set" | "/team" | "/unset" | "/reset"))
        && !matches!(kind, "private" | "channel")
        && msg["sender_chat"]["id"].as_i64() != Some(id)
        && !tg
            .admin(&chat, msg["from"]["id"].as_i64().unwrap_or_default())
            .await
    {
        let action = if poll {
            "создавать опрос"
        } else {
            "настраивать или менять команду"
        };
        let warning = tg
            .send(
                &chat,
                &format!("⛔️ Только администратор этой группы может {action}."),
            )
            .await;
        tg.delete_later(&chat, warning.into_iter().chain(message_id).collect());
        return Ok(());
    }

    let bound = tg.store.team(&chat);
    let query = if args.is_empty() {
        bound.as_deref().unwrap_or(default)
    } else {
        args
    };
    let name = team_name(query);
    let team = if name.is_empty() { default } else { name };
    let answer = match cmd {
        "/start" | "/help" => help(kind, bound.as_deref(), default),
        "/set" | "/team" => {
            let name = team_name(args);
            if name.is_empty() {
                "Укажите команду:\n`/set Название Команды`\nДивизион определяется по расписанию лиги.".into()
            } else {
                tg.store.bind(&chat, name)?;
                format!(
                    "✅ Чат успешно привязан!\n\n🏀 Команда: *{name}*\n\n\
                     Дивизион определяется по расписанию лиги. Анонсы с опросами будут приходить сюда автоматически.\n\
                     Ближайшая игра — `/game`."
                )
            }
        }
        "/unset" | "/reset" => {
            if tg.store.unbind(&chat)? {
                format!(
                    "🗑 Привязка к команде *{}* удалена.\nБот больше не отслеживает игры для этого чата.",
                    bound.as_deref().unwrap_or(default)
                )
            } else {
                "ℹ️ К этому чату не привязана ни одна команда.".into()
            }
        }
        "/scout" | "/скаут" => scout::fetch(abl, team, !args.is_empty()).await,
        "/schedule" | "/calendar" => abl.schedule(team).await.unwrap_or_else(|_| NETWORK_ERROR.into()),
        "/game" | "/next" | "/abl" | "/poll" | "/опрос" => match abl.next(team).await {
            Err(_) => NETWORK_ERROR.into(),
            Ok(None) => format!("Пока нет открытых назначенных игр для команды *{team}*."),
            Ok(Some(game)) if poll => {
                if tg.poll(&chat, &game.poll_question(), message_id).await.is_some() {
                    return Ok(());
                }
                "⚠️ Не удалось создать опрос. Попробуйте позже.".into()
            }
            Ok(Some(game)) => game.card("Расписание игры"),
        },
        "/mlbl" => "🏀 Этот бот предназначен для лиги ABL. Используйте команду `/game` для просмотра расписания матчей ABL.".into(),
        _ => return Ok(()),
    };
    tg.send(&chat, &answer).await;
    Ok(())
}

async fn announce(tg: &Telegram, chat: &str, team: &str, game: &Game) -> Result<()> {
    let gid = game.id();
    if gid <= 0 || game.dt < chrono::Utc::now() {
        return Ok(());
    }
    if tg.store.delivery(chat, team, gid)? == Delivery::Announce {
        let card = game.card("Новое расписание матча!");
        let Some(mid) = tg.send(chat, &card).await else {
            return Ok(());
        };
        tg.store.record(chat, team, gid, Some(mid))?;
    }
    if let Delivery::Poll(reply) = tg.store.delivery(chat, team, gid)? {
        if tg.poll(chat, &game.poll_question(), reply).await.is_some() {
            tg.store.record(chat, team, gid, None)?;
        }
    }
    Ok(())
}

async fn tick(tg: &Telegram, abl: &Abl) -> Result<()> {
    let subscriptions = tg.store.subscriptions()?;
    let teams = subscriptions.values().cloned().collect();
    let games = abl.watch(&teams).await?;
    for (chat, team) in subscriptions {
        if let Some(upcoming) = games.get(&team) {
            for game in upcoming {
                announce(tg, &chat, &team, game).await?;
            }
        }
    }
    Ok(())
}

async fn monitor(tg: &Telegram, abl: &Abl) -> Result<()> {
    let mut online = false;
    loop {
        let started = Instant::now();
        match tick(tg, abl).await {
            Ok(()) => {
                if !online {
                    println!(
                        "Мониторинг ABL работает, интервал {} с",
                        CHECK_INTERVAL.as_secs()
                    );
                }
                online = true;
                sleep(
                    CHECK_INTERVAL
                        .saturating_sub(started.elapsed())
                        .max(Duration::from_secs(1)),
                )
                .await;
            }
            Err(error) => {
                eprintln!("Не удалось проверить расписание: {error}. Повтор через 60 с.");
                online = false;
                sleep(Duration::from_secs(60)).await;
            }
        }
    }
}

async fn commands(
    tg: &Telegram,
    abl: Arc<Abl>,
    default: String,
    mut rx: mpsc::Receiver<Value>,
) -> Result<()> {
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            result = jobs.join_next(), if !jobs.is_empty() => {
                if let Some(Err(_)) = result { eprintln!("Не удалось выполнить команду"); }
            }
            msg = rx.recv(), if jobs.len() < 4 => {
                let msg = msg.context("Остановлен приём команд")?;
                let (tg, abl, default) = (tg.clone(), abl.clone(), default.clone());
                jobs.spawn(async move {
                    if let Err(e) = handle(&tg, &abl, &default, &msg).await {
                        eprintln!("Ошибка обработки команды: {e}");
                        if let Some(id) = msg["chat"]["id"].as_i64() {
                            tg.send(&id.to_string(), "⚠️ Не удалось сохранить настройки. Повторите позже.").await;
                        }
                    }
                });
            }
        }
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    if env::var_os("RAILWAY_PROJECT_ID").is_none() {
        let _ = dotenvy::from_path(".env");
    }
    let token = env::var("BOT_TOKEN").context("Задайте BOT_TOKEN")?;
    let token = token.trim();
    anyhow::ensure!(
        !token.is_empty()
            && token.contains(':')
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b":_-".contains(&b)),
        "Проверьте BOT_TOKEN"
    );
    let volume = env::var("RAILWAY_VOLUME_MOUNT_PATH").unwrap_or_default();
    if env::var_os("RAILWAY_PROJECT_ID").is_some() && volume.is_empty() {
        return Err(anyhow!(
            "Диск Railway не подключён. Проверьте RAILWAY_VOLUME_MOUNT_PATH."
        ));
    }
    let dir = Path::new(if volume.is_empty() { "." } else { &volume });
    let store = Arc::new(Store::open(dir)?);
    let default = ["DEFAULT_TEAM", "TEAM_NAME"]
        .into_iter()
        .filter_map(|k| env::var(k).ok())
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "БК Путилково".into());
    let league = env::var("LEAGUE_ID")
        .unwrap_or_else(|_| "2".into())
        .parse()
        .context("Проверьте LEAGUE_ID")?;
    let client = client()?;
    let abl = Arc::new(Abl::new(client.clone(), league));
    println!(
        "ABL Bot · Rust {} · активных подписок: {}",
        env!("CARGO_PKG_VERSION"),
        store.subscriptions()?.len()
    );
    let tg = Telegram::new(client, token.to_owned(), store);
    while let Err(e) = tg.check().await {
        eprintln!("Не удалось подключиться: {e}. Повтор через 15 с.");
        sleep(Duration::from_secs(15)).await;
    }
    println!("Telegram getMe OK");
    let (tx, rx) = mpsc::channel(64);
    tokio::select! {
        result = tg.listen(tx) => result,
        result = commands(&tg, abl.clone(), default, rx) => result,
        result = monitor(&tg, &abl) => result,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}
