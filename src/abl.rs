use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};
use reqwest::{header::HeaderMap, Client};
use serde_json::Value;
use tokio::{sync::Mutex, time::sleep};

pub fn msk() -> FixedOffset {
    FixedOffset::east_opt(3 * 3600).unwrap()
}

fn clean(name: &str) -> String {
    name.to_lowercase()
        .replace('ё', "е")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || ('а'..='я').contains(c))
        .collect()
}

fn visual(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'a' => 'а',
            'c' => 'с',
            'e' => 'е',
            'k' => 'к',
            'o' => 'о',
            'p' => 'р',
            'x' => 'х',
            'y' => 'у',
            _ => c,
        })
        .collect()
}

fn latin(s: &str) -> String {
    const LETTERS: [&str; 32] = [
        "a", "b", "v", "g", "d", "e", "zh", "z", "i", "y", "k", "l", "m", "n", "o", "p", "r", "s",
        "t", "u", "f", "kh", "ts", "ch", "sh", "shch", "", "y", "", "e", "yu", "ya",
    ];
    let mut result = String::new();
    for c in s.chars() {
        if ('а'..='я').contains(&c) {
            result.push_str(LETTERS[c as usize - 'а' as usize]);
        } else {
            result.push(c);
        }
    }
    result
}

pub fn exact(query: &str, target: &str) -> bool {
    let (a, b) = (clean(query), clean(target));
    let translit = latin(&a);
    !a.is_empty() && (visual(&a) == visual(&b) || (!translit.is_empty() && translit == latin(&b)))
}

pub fn matches(query: &str, target: &str) -> bool {
    let (a, b) = (clean(query), clean(target));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.chars().count() < 3 {
        return a == b || target.split_whitespace().any(|w| clean(w) == a);
    }
    fn similar(a: &str, b: &str) -> bool {
        !a.is_empty() && (b.contains(a) || (b.chars().count() >= 4 && a.contains(b)))
    }
    let (v, l) = (visual(&b), latin(&b));
    if similar(&visual(&a), &v) || similar(&latin(&a), &l) {
        return true;
    }
    let mut any = false;
    for word in query.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        if word.chars().count() < 2 || matches!(word, "бк" | "bc" | "team" | "команда") {
            continue;
        }
        let w = clean(word);
        let translit = latin(&w);
        if w.is_empty()
            || !(v.contains(&visual(&w)) || (!translit.is_empty() && l.contains(&translit)))
        {
            return false;
        }
        any = true;
    }
    any
}

// Один ID встречается в нескольких дивизионах. При совпадении имён разных
// команд нельзя ограничивать выборку случайным ID из каталога.
#[derive(Default)]
struct TeamIndex(BTreeMap<String, Option<i64>>);

impl TeamIndex {
    fn build(rows: &[Value]) -> Self {
        let mut map = BTreeMap::new();
        for row in rows {
            let team = &row["team"];
            let (Some(name), Some(id)) = (team["name"].as_str(), team["id"].as_i64()) else {
                continue;
            };
            let name = clean(name);
            for key in [visual(&name), latin(&name)] {
                if !key.is_empty() {
                    let entry = map.entry(key).or_insert(Some(id));
                    if *entry != Some(id) {
                        *entry = None;
                    }
                }
            }
        }
        Self(map)
    }

    fn lookup(&self, name: &str) -> Option<i64> {
        let key = clean(name);
        self.0
            .get(&visual(&key))
            .or_else(|| self.0.get(&latin(&key)))
            .copied()
            .flatten()
    }
}

type Snapshot = (Instant, Arc<Vec<Value>>);

pub struct Abl {
    client: Client,
    origin: String,
    league: u64,
    index: Mutex<(Instant, Arc<TeamIndex>)>,
    commands: Mutex<BTreeMap<Option<i64>, Snapshot>>,
}

impl Abl {
    pub fn new(client: Client, league_id: u64) -> Self {
        Self {
            client,
            origin: "https://mtgame.ru".into(),
            league: league_id,
            index: Mutex::new((Instant::now(), Arc::default())),
            commands: Mutex::new(BTreeMap::new()),
        }
    }

    async fn page(&self, path: &str, stats: Option<&Value>) -> Result<(Vec<Value>, HeaderMap)> {
        let url = format!("{}{path}", self.origin);
        let mut attempt = 1;
        loop {
            let request = match stats {
                Some(payload) => self.client.post(&url).json(payload),
                None => self.client.get(&url),
            };
            let result = async {
                let response = request
                    .timeout(Duration::from_secs(30))
                    .header("User-Agent", "Mozilla/5.0")
                    .header("Referer", "https://ablforpeople.com/")
                    .send()
                    .await?
                    .error_for_status()?;
                let headers = response.headers().clone();
                Ok::<_, reqwest::Error>((response.json::<Vec<Value>>().await?, headers))
            }
            .await;
            match result {
                Ok(data) => return Ok(data),
                Err(e) if attempt >= 3 || e.status().is_some_and(|s| s.is_client_error()) => {
                    return Err(e.into())
                }
                Err(_) => {
                    sleep(Duration::from_secs(2 * attempt)).await;
                    attempt += 1;
                }
            }
        }
    }

    pub async fn get(&self, path: &str) -> Result<Vec<Value>> {
        Ok(self.page(path, None).await?.0)
    }

    pub async fn post_stats(&self, payload: &Value) -> Result<(Vec<Value>, Option<usize>)> {
        let (rows, headers) = self
            .page("/api/v1/basketball_statistic/", Some(payload))
            .await?;
        let count = headers
            .get("x-page-count")
            .map(|h| h.to_str()?.parse::<usize>().map_err(anyhow::Error::from))
            .transpose()?;
        Ok((rows, count))
    }

    pub async fn season_catalog(&self) -> Result<(Value, Vec<Value>)> {
        let seasons = self
            .get(&format!(
                "/api/v1/league/{}/tournament_seasons/?not_closed=1&size=100",
                self.league
            ))
            .await?;
        let Some(season) = seasons.into_iter().next() else {
            return Ok((Value::Null, vec![]));
        };
        let id = season["id"].as_i64().context("Нет ID сезона ABL")?;
        let teams = self
            .get(&format!("/api/v1/tournament_season/{id}/teams/?short=1"))
            .await?;
        Ok((season, teams))
    }

    async fn team_index(&self) -> Arc<TeamIndex> {
        let mut guard = self.index.lock().await;
        if Instant::now() >= guard.0 {
            // Справочник нужен только для уточнения ID. Не задерживаем расписание
            // на время всех повторов, если этот отдельный API завис.
            let catalog = tokio::time::timeout(Duration::from_secs(8), self.season_catalog())
                .await
                .context("таймаут каталога")
                .and_then(|res| res);
            match catalog {
                Ok((_, rows)) => {
                    *guard = (
                        Instant::now() + Duration::from_secs(3600),
                        Arc::new(TeamIndex::build(&rows)),
                    );
                }
                Err(e) => {
                    eprintln!("Не удалось обновить каталог команд ABL: {e}");
                    guard.0 = Instant::now() + Duration::from_secs(60);
                }
            }
        }
        guard.1.clone()
    }

    async fn games(&self, team_id: Option<i64>, watch: bool) -> Result<Vec<Value>> {
        let size = if team_id.is_some() && !watch { 30 } else { 500 };
        let mut path = format!("/api/v1/league/{}/games/?size={size}", self.league);
        if let Some(id) = team_id {
            path.push_str(&format!("&team_id={id}"));
        }
        if watch {
            let since = (Utc::now() - chrono::Duration::days(1)).date_naive();
            path.push_str(&format!("&status=open&date_from={since}"));
        }
        let mut games = Vec::new();
        let now = Utc::now();
        for page in 1..=3 {
            let (mut rows, headers) = self.page(&format!("{path}&page={page}"), None).await?;
            // В кэш попадают только данные для календаря, опросов и скаутинга.
            for row in &mut rows {
                if let Some(fields) = row.as_object_mut() {
                    fields.retain(|key, _| {
                        matches!(
                            key.as_str(),
                            "id" | "status"
                                | "datetime"
                                | "team"
                                | "competitor_team"
                                | "tournament"
                                | "tournament_court"
                                | "location"
                                | "tournament_tour"
                                | "team_score"
                                | "competitor_team_score"
                        )
                    });
                    for field in ["team", "competitor_team", "tournament", "tournament_court"] {
                        if let Some(inner) = fields.get_mut(field).and_then(Value::as_object_mut) {
                            inner.retain(|key, _| matches!(key.as_str(), "id" | "name"));
                        }
                    }
                }
            }
            let more = headers
                .get("x-page-next-link")
                .is_some_and(|h| !h.is_empty())
                && (watch || rows.iter().any(|g| datetime(g).is_some_and(|dt| dt >= now)));
            games.extend(rows);
            if !more {
                break;
            }
        }
        Ok(games)
    }

    async fn command_games(&self, team: &str) -> Result<(Option<i64>, Arc<Vec<Value>>)> {
        let id = self.team_index().await.lookup(team);
        let cached = self.commands.lock().await.get(&id).cloned();
        if let Some((at, rows)) = &cached {
            if at.elapsed() < Duration::from_secs(10) {
                return Ok((id, rows.clone()));
            }
        }
        let games = match self.games(id, false).await {
            Ok(rows) => Arc::new(rows),
            Err(err) => {
                if let Some((at, rows)) = cached {
                    if at.elapsed() < Duration::from_secs(6 * 3600) {
                        eprintln!("Сбой ABL, использую сохранённое расписание: {err}");
                        return Ok((id, rows));
                    }
                }
                return Err(err);
            }
        };
        let mut cache = self.commands.lock().await;
        // Ограничиваем память при запросах множества разных команд.
        if cache.len() >= 16 && !cache.contains_key(&id) {
            if let Some(&key) = cache.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| k) {
                cache.remove(&key);
            }
        }
        cache.insert(id, (Instant::now(), games.clone()));
        Ok((id, games))
    }

    pub async fn next(&self, team: &str) -> Result<Option<Game>> {
        let (id, rows) = self.command_games(team).await?;
        Ok(upcoming(&rows, team, id).into_iter().next())
    }

    pub async fn schedule(&self, team: &str) -> Result<String> {
        let (id, rows) = self.command_games(team).await?;
        Ok(calendar(&rows, team, id))
    }

    pub async fn watch(&self, teams: &BTreeSet<String>) -> Result<BTreeMap<String, Vec<Game>>> {
        if teams.is_empty() {
            return Ok(BTreeMap::new());
        }
        let index = self.team_index().await;
        let id = if teams.len() == 1 {
            teams.first().and_then(|t| index.lookup(t))
        } else {
            None
        };
        // Отдельная свежая выборка для рассылки. Никогда не используем старые данные команд.
        let rows = self.games(id, true).await?;
        Ok(teams
            .iter()
            .map(|name| (name.clone(), upcoming(&rows, name, index.lookup(name))))
            .collect())
    }
}

#[derive(Clone, Debug)]
pub struct Game {
    pub raw: Value,
    pub is_left: bool,
    pub dt: DateTime<Utc>,
}

fn datetime(row: &Value) -> Option<DateTime<Utc>> {
    let s = row["datetime"].as_str()?;
    s.parse()
        .ok()
        .or_else(|| s.parse::<NaiveDateTime>().ok().map(|d| d.and_utc()))
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn side(row: &Value, query: &str, id: Option<i64>) -> Option<bool> {
    for (field, left) in [("team", true), ("competitor_team", false)] {
        let team = &row[field];
        let hit = match (id, team["id"].as_i64()) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => matches(query, text(&team["name"])),
        };
        if hit {
            return Some(left);
        }
    }
    None
}

fn upcoming(rows: &[Value], team: &str, id: Option<i64>) -> Vec<Game> {
    let now = Utc::now();
    let mut games: Vec<_> = rows
        .iter()
        .filter(|g| g["status"] == "open" && g["id"].as_i64().is_some_and(|v| v > 0))
        .filter_map(|row| {
            let dt = datetime(row).filter(|dt| *dt >= now)?;
            let is_left = side(row, team, id)?;
            Some(Game {
                raw: row.clone(),
                dt,
                is_left,
            })
        })
        .collect();
    games.sort_by_key(|g| g.dt);
    games
}

fn form(left: bool) -> &'static str {
    if left {
        "⚪️ СВЕТЛАЯ"
    } else {
        "⚫️ ЧЁРНАЯ"
    }
}

fn opponent(row: &Value, left: bool) -> &str {
    text(&row[if left { "competitor_team" } else { "team" }]["name"])
}

fn division(row: &Value) -> &str {
    row["tournament"]["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("ABL")
}

impl Game {
    pub fn id(&self) -> i64 {
        self.raw["id"].as_i64().unwrap_or_default()
    }

    pub fn card(&self, title: &str) -> String {
        let g = &self.raw;
        let tour = match &g["tournament_tour"] {
            Value::Number(n) => format!(" ({n} тур)"),
            Value::String(s) if !s.is_empty() => format!(" ({s} тур)"),
            _ => String::new(),
        };
        let court = text(&g["tournament_court"]["name"]);
        let location = text(&g["location"]);
        let place = match (court, location) {
            ("", "") => "Уточняется".to_owned(),
            ("", loc) => loc.to_owned(),
            (c, "") => c.to_owned(),
            (c, l) if c == l => c.to_owned(),
            (c, l) => format!("{c} ({l})"),
        };
        format!("🏀 *{title}{tour}*\n\n⚔️ *Матч:* {} — {}\n🏆 *Дивизион:* {}\n📅 *Когда:* {} (МСК)\n📍 *Зал:* {place}\n👕 *Форма:* {}",
            text(&g["team"]["name"]),text(&g["competitor_team"]["name"]),division(g),
            self.dt.with_timezone(&msk()).format("%d.%m.%Y в %H:%M"),form(self.is_left))
    }

    pub fn poll_question(&self) -> String {
        let opp = opponent(&self.raw, self.is_left);
        let label = if opp.is_empty() {
            String::new()
        } else {
            format!(" vs {opp}")
        };
        format!(
            "🏀 Игра{label} ({}): будешь?",
            self.dt.with_timezone(&msk()).format("%d.%m в %H:%M")
        )
        .chars()
        .take(300)
        .collect()
    }
}

fn calendar(rows: &[Value], team: &str, id: Option<i64>) -> String {
    let now = Utc::now();
    let mut games: Vec<_> = rows
        .iter()
        .filter_map(|g| Some((datetime(g), g, side(g, team, id)?)))
        .collect();
    if games.is_empty() {
        return format!("Игр для команды *{team}* не найдено.");
    }
    games.sort_by_key(|(dt, _, _)| (dt.is_none(), *dt));
    let mut out = format!("📅 *Календарь матчей ABL для {team}:*");
    let mut open = games
        .iter()
        .filter(|(dt, g, _)| g["status"] == "open" && dt.is_none_or(|d| d >= now))
        .take(5)
        .peekable();
    if open.peek().is_some() {
        out.push_str("\n\n*⏳ Ближайшие запланированные матчи:*");
        for (dt, g, left) in open {
            let time = dt
                .map(|d| d.with_timezone(&msk()).format("%d.%m в %H:%M").to_string())
                .unwrap_or_else(|| "Дата уточняется".into());
            let court = [text(&g["tournament_court"]["name"]), text(&g["location"])]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or("Зал уточняется");
            out.push_str(&format!(
                "\n• *{time}* — vs {} ({}) | {} | {court}",
                opponent(g, *left),
                form(*left),
                division(g)
            ));
        }
    }
    let closed: Vec<_> = games
        .iter()
        .rev()
        .filter(|(_, g, _)| g["status"] == "closed")
        .take(5)
        .collect();
    if !closed.is_empty() {
        out.push_str("\n\n*🏁 Завершённые матчи:*");
        for (_, g, _) in closed.into_iter().rev() {
            out.push_str(&format!(
                "\n• {} {}:{} {}",
                text(&g["team"]["name"]),
                g["team_score"].as_i64().unwrap_or_default(),
                g["competitor_team_score"].as_i64().unwrap_or_default(),
                text(&g["competitor_team"]["name"])
            ));
        }
    }
    out
}
