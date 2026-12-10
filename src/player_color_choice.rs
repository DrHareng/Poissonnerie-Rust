use std::path::Path;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};

use crate::migrate::migrate;

const MAX_COLORS_PER_GROUP: usize = 10;

pub struct PlayerColorChoiceStore {
    conn: Mutex<Connection>,
}

impl PlayerColorChoiceStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("impossible de créer {}", parent.display()))?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("impossible d'ouvrir {}", path.display()))?;
        migrate(&conn)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn list_for_user(&self, player_id: i64) -> Result<(Vec<String>, Vec<String>)> {
        Ok((
            self.list_group(player_id, 1)?,
            self.list_group(player_id, 2)?,
        ))
    }

    pub fn remember_pair(
        &self,
        player_id: i64,
        color_g1: Option<&str>,
        color_g2: Option<&str>,
    ) -> Result<(Vec<String>, Vec<String>)> {
        if let Some(color) = color_g1 {
            self.remember(player_id, 1, color)?;
        }
        if let Some(color) = color_g2 {
            self.remember(player_id, 2, color)?;
        }
        self.list_for_user(player_id)
    }

    pub fn remember(&self, player_id: i64, groupe: i64, color: &str) -> Result<Vec<String>> {
        if groupe != 1 && groupe != 2 {
            bail!("groupe invalide");
        }
        let color = normalize_color(color)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;

        let next: i64 = tx.query_row(
            "
            SELECT COALESCE(MAX(incr), 0) + 1
            FROM player_color_choice
            WHERE player_id = ?1 AND groupe = ?2
            ",
            params![player_id, groupe],
            |row| row.get(0),
        )?;

        tx.execute(
            "
            INSERT INTO player_color_choice (player_id, groupe, color, incr)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(player_id, groupe, color) DO UPDATE SET incr = excluded.incr
            ",
            params![player_id, groupe, color, next],
        )?;

        let mut stale_ids = tx
            .prepare(
                "
                SELECT id
                FROM player_color_choice
                WHERE player_id = ?1 AND groupe = ?2
                ORDER BY incr ASC, id ASC
                ",
            )?
            .query_map(params![player_id, groupe], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        if stale_ids.len() > MAX_COLORS_PER_GROUP {
            let excess = stale_ids.len() - MAX_COLORS_PER_GROUP;
            for id in stale_ids.drain(..excess) {
                tx.execute(
                    "DELETE FROM player_color_choice WHERE id = ?1",
                    params![id],
                )?;
            }
        }

        let colors = {
            let mut stmt = tx.prepare(
                "
                SELECT color
                FROM player_color_choice
                WHERE player_id = ?1 AND groupe = ?2
                ORDER BY incr DESC, id DESC
                LIMIT ?3
                ",
            )?;
            let rows = stmt.query_map(params![player_id, groupe, MAX_COLORS_PER_GROUP as i64], |row| {
                row.get::<_, String>(0)
            })?;
            let mut colors = Vec::new();
            for row in rows {
                colors.push(row?);
            }
            colors
        };

        tx.commit()?;
        Ok(colors)
    }

    fn list_group(&self, player_id: i64, groupe: i64) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "
            SELECT color
            FROM player_color_choice
            WHERE player_id = ?1 AND groupe = ?2
            ORDER BY incr DESC, id DESC
            LIMIT ?3
            ",
        )?;
        let rows = stmt.query_map(params![player_id, groupe, MAX_COLORS_PER_GROUP as i64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut colors = Vec::new();
        for row in rows {
            colors.push(row?);
        }
        Ok(colors)
    }
}

fn normalize_color(raw: &str) -> Result<String> {
    let text = raw.trim().trim_start_matches('#').to_ascii_uppercase();
    let expanded = match text.len() {
        3 if text.chars().all(|char| char.is_ascii_hexdigit()) => text
            .chars()
            .flat_map(|char| [char, char])
            .collect::<String>(),
        6 if text.chars().all(|char| char.is_ascii_hexdigit()) => text,
        _ => bail!("couleur invalide"),
    };
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::match_record::now_unix;

    fn open_temp() -> (std::path::PathBuf, PlayerColorChoiceStore) {
        let path = std::env::temp_dir().join(format!(
            "poissonnerie-player-colors-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::remove_file(&path);
        let store = PlayerColorChoiceStore::open(&path).unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "
            INSERT INTO users (discord_id, username, display_name, avatar_url, created_at, last_login_at)
            VALUES ('d1', 'u1', 'User', '', 1, 1)
            ",
            [],
        )
        .unwrap();
        drop(conn);
        (path, store)
    }

    #[test]
    fn remembers_per_group_with_cap_and_reuse() {
        let (path, store) = open_temp();
        for i in 0..12 {
            store
                .remember(1, 1, &format!("{:02}0000", i))
                .unwrap();
        }
        let g1 = store.list_group(1, 1).unwrap();
        assert_eq!(g1.len(), 10);
        assert_eq!(g1[0], "110000");
        assert!(!g1.iter().any(|c| c == "000000" || c == "010000"));

        store.remember(1, 2, "AABBCC").unwrap();
        let (listed_g1, listed_g2) = store.list_for_user(1).unwrap();
        assert_eq!(listed_g1.len(), 10);
        assert_eq!(listed_g2, vec!["AABBCC".to_string()]);

        store.remember(1, 1, "050000").unwrap();
        let g1 = store.list_group(1, 1).unwrap();
        assert_eq!(g1[0], "050000");
        assert_eq!(g1.iter().filter(|c| *c == "050000").count(), 1);

        let _ = std::fs::remove_file(path);
    }
}
