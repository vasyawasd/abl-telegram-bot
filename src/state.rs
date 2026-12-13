use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

type Chats = BTreeMap<String, Chat>;

#[derive(Default, Deserialize, Serialize)]
struct Chat {
    team: String,
    #[serde(default = "enabled")]
    enabled: bool,
    #[serde(default)]
    last_game_id: Option<i64>,
    #[serde(default)]
    reminded_stages: BTreeSet<String>,
    #[serde(default)]
    announcement_message_ids: BTreeMap<String, i64>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

fn enabled() -> bool {
    true
}

#[derive(Debug, PartialEq)]
pub enum Delivery {
    Announce,
    Poll(Option<i64>),
    Done,
}

struct Data {
    chats: Chats,
    dirty: bool,
}

pub struct Store {
    dir: PathBuf,
    data: Mutex<Data>,
    _lock: File,
}

fn read(path: &Path) -> Result<Chats> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name().unwrap().to_string_lossy()
    ));
    let mut options = OpenOptions::new();
    options.write(true).truncate(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)?;
    #[cfg(unix)]
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(".bot.lock"))?;
        lock.try_lock()
            .context("Уже запущен другой экземпляр бота")?;
        let path = dir.join("chats.json");
        let backup = dir.join("chats.json.bak");
        let chats = if !path.try_exists()? && !backup.try_exists()? {
            Chats::new()
        } else {
            match read(&path) {
                Ok(chats) => chats,
                Err(_) => {
                    let recovered = read(&backup)
                        .context("Не удалось прочитать настройки и резервную копию")?;
                    if path.try_exists()? {
                        fs::rename(
                            &path,
                            dir.join(format!(
                                "chats.json.corrupt-{}",
                                chrono::Utc::now().timestamp_millis()
                            )),
                        )?;
                    }
                    write_atomic(&path, &serde_json::to_vec_pretty(&recovered)?)?;
                    eprintln!("Настройки восстановлены из резервной копии.");
                    recovered
                }
            }
        };
        Ok(Self {
            dir: dir.into(),
            data: Mutex::new(Data {
                chats,
                dirty: false,
            }),
            _lock: lock,
        })
    }

    fn flush(&self, data: &mut Data) -> Result<()> {
        if data.dirty {
            let path = self.dir.join("chats.json");
            if path.try_exists()? {
                write_atomic(&self.dir.join("chats.json.bak"), &fs::read(&path)?)?;
            }
            write_atomic(&path, &serde_json::to_vec_pretty(&data.chats)?)?;
            data.dirty = false;
        }
        Ok(())
    }

    // Не держим блокировку во время сетевых запросов. При сбое диска отметки
    // остаются в памяти, до следующей рассылки повторяем запись.
    fn change(&self, update: impl FnOnce(&mut Chats) -> bool) -> Result<bool> {
        let mut data = self.data.lock().unwrap();
        let changed = update(&mut data.chats);
        data.dirty |= changed;
        self.flush(&mut data)?;
        Ok(changed)
    }

    pub fn team(&self, chat: &str) -> Option<String> {
        self.data
            .lock()
            .unwrap()
            .chats
            .get(chat)
            .map(|c| c.team.clone())
    }

    pub fn subscriptions(&self) -> Result<BTreeMap<String, String>> {
        let mut data = self.data.lock().unwrap();
        self.flush(&mut data)?;
        Ok(data
            .chats
            .iter()
            .filter(|(_, c)| c.enabled && !c.team.is_empty())
            .map(|(id, c)| (id.clone(), c.team.clone()))
            .collect())
    }

    pub fn bind(&self, chat: &str, team: &str) -> Result<bool> {
        self.change(|chats| {
            let c = chats.entry(chat.to_owned()).or_default();
            if c.team != team {
                *c = Chat {
                    team: team.to_owned(),
                    ..Chat::default()
                };
            }
            c.enabled = true;
            c.extra.remove("division");
            true
        })
    }

    pub fn unbind(&self, chat: &str) -> Result<bool> {
        self.change(|chats| chats.remove(chat).is_some())
    }

    pub fn disable(&self, chat: &str) {
        if let Err(e) = self.change(|chats| {
            let Some(c) = chats.get_mut(chat) else {
                return false;
            };
            std::mem::replace(&mut c.enabled, false)
        }) {
            eprintln!("Не удалось сохранить отключение чата: {e}");
        }
    }

    pub fn delivery(&self, chat: &str, team: &str, gid: i64) -> Result<Delivery> {
        let mut data = self.data.lock().unwrap();
        self.flush(&mut data)?;
        let Some(c) = data.chats.get(chat).filter(|c| c.enabled && c.team == team) else {
            return Ok(Delivery::Done);
        };
        if c.last_game_id != Some(gid) && !c.reminded_stages.contains(&format!("{gid}:announced")) {
            Ok(Delivery::Announce)
        } else if !c.reminded_stages.contains(&format!("{gid}:poll")) {
            Ok(Delivery::Poll(
                c.announcement_message_ids.get(&gid.to_string()).copied(),
            ))
        } else {
            Ok(Delivery::Done)
        }
    }

    pub fn record(
        &self,
        chat: &str,
        team: &str,
        gid: i64,
        announcement: Option<i64>,
    ) -> Result<bool> {
        self.change(|chats| {
            let Some(c) = chats.get_mut(chat).filter(|c| c.enabled && c.team == team) else {
                return false;
            };
            if let Some(mid) = announcement {
                if let Some(old) = c.last_game_id.replace(gid) {
                    c.reminded_stages.insert(format!("{old}:announced"));
                }
                c.reminded_stages.insert(format!("{gid}:announced"));
                c.announcement_message_ids.insert(gid.to_string(), mid);
            } else {
                c.reminded_stages.insert(format!("{gid}:poll"));
            }
            true
        })
    }
}
