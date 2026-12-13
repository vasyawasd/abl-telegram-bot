use std::collections::{BTreeMap, HashSet};

use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::abl::{exact, matches, msk, Abl};

pub async fn fetch(abl: &Abl, team: &str, direct: bool) -> String {
    if team.trim().is_empty() {
        return "Укажите название команды после /scout.".into();
    }
    load(abl, team, direct)
        .await
        .unwrap_or_else(|_| "⚠️ Не удалось получить статистику ABL. Попробуйте позже.".into())
}

// Сопоставляем каноническое имя, а не псевдоним команды в конкретном турнире.
fn choose<'a>(catalog: &'a [Value], query: &str) -> Result<&'a Value, String> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut precise = Vec::new();
    for row in catalog {
        let team = &row["team"];
        let (Some(id), Some(name)) = (team["id"].as_u64(), team["name"].as_str()) else {
            continue;
        };
        if !seen.insert(id) {
            continue;
        }
        if exact(query, name) {
            precise.push(team);
        } else if matches(query, name) {
            found.push(team);
        }
    }
    if !precise.is_empty() {
        found = precise;
    }
    match found.as_slice() {
        [team] => Ok(team),
        [] => Err(format!(
            "Команда {query:.100} не найдена в каталоге текущего сезона ABL. Уточните название."
        )),
        _ => {
            let names = found
                .iter()
                .take(8)
                .map(|t| format!("{:.80}", t["name"].as_str().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "Найдено несколько команд: {names}. Укажите более точное название после /scout."
            ))
        }
    }
}

async fn load(abl: &Abl, name: &str, direct: bool) -> Result<String> {
    let (team, season, allowed, date) = if direct {
        let (season, catalog) = abl.season_catalog().await?;
        if season.is_null() {
            return Ok("В ABL пока нет доступного сезона.".into());
        }
        let team = match choose(&catalog, name) {
            Ok(team) => team,
            Err(message) => return Ok(message),
        };
        let allowed = catalog
            .iter()
            .filter(|row| row["team"]["id"] == team["id"])
            .filter_map(|row| row["tournament_id"].as_u64())
            .collect::<HashSet<_>>();
        (team.clone(), Some(season), allowed, None)
    } else {
        let game = match abl.next(name).await {
            Ok(Some(game)) => game,
            Ok(None) => {
                return Ok(format!(
                    "Пока нет назначенной ближайшей игры для команды {name:.100}."
                ))
            }
            Err(_) => return Ok("⚠️ Не удалось получить расписание ABL. Попробуйте позже.".into()),
        };
        let opponent = if game.is_left {
            "competitor_team"
        } else {
            "team"
        };
        let tournament = game.raw["tournament"]["id"]
            .as_u64()
            .context("tournament")?;
        (
            game.raw[opponent].clone(),
            None,
            HashSet::from([tournament]),
            Some(game.dt),
        )
    };

    let team_id = team["id"].as_u64().context("team")?;
    let team_name = team["name"].as_str().context("team name")?;
    let memberships = abl
        .get(&format!("/api/v1/team/{team_id}/tournament_teams/"))
        .await?;
    let selected = memberships
        .iter()
        .filter(|m| {
            m["tournament"]["id"]
                .as_u64()
                .is_some_and(|id| allowed.contains(&id))
        })
        .max_by_key(|m| {
            (
                m["tournament"]["date"].as_str(),
                m["tournament"]["id"].as_u64(),
            )
        });
    let Some(member) = selected else {
        return Ok(format!(
            "Для команды {team_name:.100} пока нет турнира в текущем сезоне."
        ));
    };
    let tournament = &member["tournament"];
    let tournament_id = tournament["id"].as_u64().context("tournament")?;
    let season = season.as_ref().unwrap_or(&tournament["season"]);
    let season_id = season["id"].as_u64().context("season")?;
    let season_name = season["name"].as_str().unwrap_or("ABL");
    let rows = statistics(abl, team_id, season_id, "tournament_team_user").await?;
    if rows.is_empty() {
        return Ok(report(team_name, season_name, date, None, vec![]));
    }
    let membership_id = member["id"].as_u64().context("membership")?;
    let path = format!("/api/v1/tournament_team/{membership_id}/users/");
    let (roster, totals) =
        tokio::join!(abl.get(&path), statistics(abl, team_id, season_id, "team"));
    // Сбой командной статистики не мешает показать игроков.
    let attendance = totals
        .ok()
        .and_then(|teams| attendance(team_id, &rows, &teams));
    let players = players(team_id, tournament_id, &rows, &roster?)?;
    Ok(report(team_name, season_name, date, attendance, players))
}

async fn statistics(abl: &Abl, team: u64, season: u64, group: &str) -> Result<Vec<Value>> {
    let mut rows = vec![];
    for page in 1..=10 {
        let (batch, total) = abl
            .post_stats(&json!({
                "group_by":group, "team_id":team, "tournament_season_ids":season.to_string(),
                "only_closed":"1", "per_game":"0", "page":page, "size":100
            }))
            .await?;
        let empty = batch.is_empty();
        rows.extend(batch);
        if total.is_none_or(|n| rows.len() >= n) {
            return Ok(rows);
        }
        ensure!(!empty, "incomplete stats");
    }
    bail!("too many stats pages")
}

fn games(row: &Value) -> Option<u64> {
    let n = &row["games_count"];
    n.as_u64().or_else(|| n.as_str()?.parse().ok())
}

fn attendance(team: u64, rows: &[Value], teams: &[Value]) -> Option<(f64, u64)> {
    let [total] = teams else { return None };
    let count = games(total)?;
    if count == 0 || total["team_id"] != team {
        return None;
    }
    let sum = rows.iter().try_fold(0_u64, |sum, row| {
        sum.checked_add(games(row).filter(|n| *n <= count)?)
    })?;
    Some((sum as f64 / count as f64, count))
}

#[derive(Default)]
struct Player {
    label: String,
    priority: (bool, u64),
    games: u64,
    totals: BTreeMap<&'static str, f64>,
}

impl Player {
    fn avg(&self, key: &str) -> f64 {
        self.totals[key] / self.games as f64
    }
}

fn label(member: &Value) -> String {
    let person = &member["league_player"];
    let name = format!(
        "{} {}",
        person["last_name"].as_str().unwrap_or_default(),
        person["first_name"].as_str().unwrap_or_default()
    );
    let name = if name.trim().is_empty() {
        "Игрок"
    } else {
        name.trim()
    };
    let number = match &member["team_user"]["number"] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => "?".into(),
    };
    format!("№{number:.8} {name:.60}")
}

fn players(team: u64, tournament: u64, rows: &[Value], roster: &[Value]) -> Result<Vec<Player>> {
    let mut active = HashSet::new();
    for member in roster
        .iter()
        .chain(rows.iter().map(|r| &r["tournament_team_user"]))
    {
        if member["active"] != false {
            active.insert(member["league_player"]["id"].as_u64().context("player")?);
        }
    }
    // Один игрок может сменить дивизион и номер. Суммы делим только после объединения этапов.
    let mut grouped = BTreeMap::<u64, Player>::new();
    for row in rows {
        ensure!(row["team_id"] == team, "foreign team");
        let member = &row["tournament_team_user"];
        let id = member["league_player"]["id"].as_u64().context("player")?;
        if !active.contains(&id) {
            continue;
        }
        let p = grouped.entry(id).or_default();
        p.games = p
            .games
            .checked_add(games(row).context("games")?)
            .context("games overflow")?;
        for key in [
            "points",
            "rebounds",
            "assists",
            "steals",
            "blocks",
            "three_points_made",
            "three_point_attempts",
            "player_efficiency",
        ] {
            let value = row[key]
                .as_f64()
                .or_else(|| row[key].as_str()?.parse().ok())
                .context(key)?;
            ensure!(value >= 0. || key == "player_efficiency", "negative stat");
            let total = p.totals.entry(key).or_default();
            *total += value;
            ensure!(total.is_finite(), "non-finite stat");
        }
        let phase = member["tournament_team"]["tournament_id"]
            .as_u64()
            .context("phase")?;
        let priority = (phase == tournament, phase);
        if p.label.is_empty() || priority > p.priority {
            p.priority = priority;
            p.label = label(member);
        }
    }
    Ok(grouped.into_values().filter(|p| p.games > 0).collect())
}

fn decimal(n: f64) -> String {
    format!("{n:.1}").replace('.', ",")
}

fn report(
    team: &str,
    season: &str,
    date: Option<DateTime<Utc>>,
    attendance: Option<(f64, u64)>,
    mut players: Vec<Player>,
) -> String {
    let season = season.strip_prefix("Сезон ").unwrap_or(season);
    let mut header = format!("🔎 *Скаутинг: {team:.100}*\n🏆 Сезон: {season:.100}");
    if let Some(dt) = date {
        header.push_str(&format!(
            "\n📅 Ближайшая игра: {} МСК",
            dt.with_timezone(&msk()).format("%d.%m.%Y в %H:%M")
        ));
    }
    if let Some((avg, games)) = attendance {
        header.push_str(&format!(
            "\n👥 Доезд: *{}* игроков/матч · Матчей *{games}*",
            decimal(avg)
        ));
    } else {
        header.push_str("\n👥 Доезд: нет данных");
    }
    if players.is_empty() {
        return format!(
            "{header}\n\nПока нет индивидуальной статистики завершённых матчей этого сезона."
        );
    }
    players.sort_by(|a, b| {
        b.avg("points")
            .total_cmp(&a.avg("points"))
            .then(b.games.cmp(&a.games))
            .then(a.label.cmp(&b.label))
    });
    let mut parts = vec![header];
    for p in players.iter().take(8) {
        let made = p.totals["three_points_made"];
        let attempts = p.totals["three_point_attempts"];
        let shots = if attempts > 0. {
            format!("{made}/{attempts} · {:.0}%", made / attempts * 100.)
        } else {
            "нет попыток".into()
        };
        parts.push(format!(
            "*{}*\nОчки *{}* · Подборы *{}*\nПередачи *{}* · Перехваты *{}*\nБлоки *{}* · Матчей *{}*\n🎯 3-очковые: {shots}",
            p.label,
            decimal(p.avg("points")),
            decimal(p.avg("rebounds")),
            decimal(p.avg("assists")),
            decimal(p.avg("steals")),
            decimal(p.avg("blocks")),
            p.games
        ));
    }
    if players.iter().all(|p| p.games < 3) {
        parts.push("Мало данных: у игроков меньше 3 матчей в этом сезоне.".into());
    }
    parts.push("*ТОП-5 игроков по КП*".into());
    players.sort_by(|a, b| {
        b.avg("player_efficiency")
            .total_cmp(&a.avg("player_efficiency"))
    });
    for (i, p) in players.iter().take(5).enumerate() {
        parts.push(format!(
            "{}. *{}*\nОчки *{}* · Подборы *{}*\nПередачи *{}* · КП *{}*",
            i + 1,
            p.label,
            decimal(p.avg("points")),
            decimal(p.avg("rebounds")),
            decimal(p.avg("assists")),
            decimal(p.avg("player_efficiency"))
        ));
    }
    parts.join("\n\n")
}
