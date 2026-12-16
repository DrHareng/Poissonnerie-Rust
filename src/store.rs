use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::match_record::{
    decode_slug_list, encode_slug_list, now_unix, report_excerpt, MatchRecord, MatchReport,
    MatchScores, MatchStatus, RecentMatchReport, ReportStatus,
};
use crate::migrate::migrate;
use crate::player::{MatchOutcome, Player};

const LEGACY_JSON_PATH: &str = "data/leaderboard.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Leaderboard {
    pub players: HashMap<String, Player>,
    #[serde(default)]
    pub matches: Vec<MatchRecord>,
    /// Plus grand `matches.id` connu (y compris `to_be_played` en base).
    /// Évite les collisions UNIQUE quand le board ignore les placeholders.
    #[serde(skip)]
    highest_match_id: u64,
    /// Chemin SQLite pour resynchroniser `highest_match_id` avant allocation.
    #[serde(skip)]
    db_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlayerArmyUsage {
    pub army_id: u32,
    pub matches: u32,
    pub last_played_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArmyMatchStats {
    pub army_id: u32,
    pub wins: u32,
    pub draws: u32,
    pub losses: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlayerArmyStats {
    pub army_id: u32,
    pub wins: u32,
    pub draws: u32,
    pub losses: u32,
    pub elo_delta: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArmyPlayerStats {
    pub player_name: String,
    pub wins: u32,
    pub draws: u32,
    pub losses: u32,
}

#[derive(Debug, Clone, Default)]
pub struct InProgressMatchUpdate {
    pub scenario_id: Option<i64>,
    pub scenario_other: Option<String>,
    pub scenario_name: Option<Option<String>>,
    /// `Some` = définir / effacer l'URL (chaîne vide → None).
    pub scenario_url: Option<String>,
    pub player1_secondary_slugs: Option<Vec<String>>,
    pub player2_secondary_slugs: Option<Vec<String>>,
    pub secondary_pool_slugs: Option<Vec<String>>,
    pub player1_chosen_secondary: Option<Option<String>>,
    pub player2_chosen_secondary: Option<Option<String>>,
    pub lieutenant_winner: Option<String>,
    pub lieutenant_winner_choice: Option<String>,
    pub lieutenant_other_choice: Option<String>,
    pub partie_step: Option<String>,
    /// Used for Combat de l'Esprit: drop the initial 3+3 draw so the draft can rewrite.
    pub clear_secondary_draws: bool,
}

impl ArmyMatchStats {
    pub fn total(&self) -> u32 {
        self.wins + self.draws + self.losses
    }

    pub fn win_rate(&self) -> f64 {
        win_rate(self.wins, self.draws, self.losses)
    }
}

impl PlayerArmyStats {
    pub fn total(&self) -> u32 {
        self.wins + self.draws + self.losses
    }

    pub fn win_rate(&self) -> f64 {
        win_rate(self.wins, self.draws, self.losses)
    }
}

impl ArmyPlayerStats {
    pub fn total(&self) -> u32 {
        self.wins + self.draws + self.losses
    }

    pub fn win_rate(&self) -> f64 {
        win_rate(self.wins, self.draws, self.losses)
    }
}

fn win_rate(wins: u32, draws: u32, losses: u32) -> f64 {
    let total = wins + draws + losses;
    if total == 0 {
        0.0
    } else {
        let effective_wins = wins as f64 + 0.5 * draws as f64;
        (effective_wins / total as f64) * 100.0
    }
}

impl Leaderboard {
    pub fn load(db_path: &Path) -> Result<Self> {
        if !db_path.exists() {
            if let Some(parent) = db_path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("impossible de créer {}", parent.display()))?;
            }
            if Path::new(LEGACY_JSON_PATH).exists() {
                let mut board = Self::load_from_json(Path::new(LEGACY_JSON_PATH))?;
                board.bind_db_path(db_path);
                board.save(db_path)?;
                return Ok(board);
            }
            return Ok(Self {
                db_path: Some(db_path.to_path_buf()),
                ..Self::default()
            });
        }

        let conn = Connection::open(db_path)
            .with_context(|| format!("impossible d'ouvrir {}", db_path.display()))?;
        migrate(&conn)?;
        purge_orphan_tournament_in_progress(&conn)?;
        close_finished_tournament_in_progress(&conn)?;

        let mut players = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT name_key, name, rating, wins, draws, losses, discord_username FROM players",
            )?;
            let rows = stmt.query_map([], |row| {
                let key: String = row.get(0)?;
                let player = Player {
                    name: row.get(1)?,
                    rating: row.get(2)?,
                    wins: row.get(3)?,
                    draws: row.get(4)?,
                    losses: row.get(5)?,
                    discord_username: row.get(6)?,
                };
                Ok((key, player))
            })?;
            for row in rows {
                let (key, player) = row?;
                players.insert(key, player);
            }
        }

        let mut matches = Vec::new();
        {
            let mut stmt = conn.prepare(
                "
                SELECT m.id, m.player1, m.player2, m.outcome,
                       m.player1_old, m.player1_new, m.player2_old, m.player2_new,
                       m.player1_objectives, m.player1_survivors,
                       m.player2_objectives, m.player2_survivors,
                       m.player1_army_id, m.player2_army_id,
                       m.scenario_id, m.scenario_other,
                       COALESCE(s.name, m.scenario_other),
                       m.tournament_id, m.tournament_phase, t.name,
                       m.status,
                       m.player1_secondary_slugs, m.player2_secondary_slugs,
                       m.player1_chosen_secondary, m.player2_chosen_secondary,
                       m.lieutenant_winner, m.lieutenant_winner_choice, m.lieutenant_other_choice,
                       m.partie_step, m.created_by,
                       m.player1_army_list_code, m.player2_army_list_code,
                       m.player1_army_list_id, m.player2_army_list_id,
                       m.recorded_at,
                       m.secondary_pool_slugs,
                       m.counts_for_elo,
                       m.scenario_url,
                       m.adversaire,
                       m.client_uuid,
                       p.name
                FROM matches m
                LEFT JOIN scenarios s ON s.id = m.scenario_id
                LEFT JOIN tournaments t ON t.id = m.tournament_id
                LEFT JOIN tournament_matches tm ON tm.elo_match_id = m.id
                LEFT JOIN pools p ON p.id = tm.pool_id
                WHERE COALESCE(m.status, '') != 'to_be_played'
                ORDER BY m.recorded_at DESC, m.id DESC
                ",
            )?;
            let rows = stmt.query_map([], row_to_match)?;
            for row in rows {
                matches.push(row?);
            }
        }

        attach_match_reports(&conn, &mut matches)?;

        if players.is_empty() && matches.is_empty() && Path::new(LEGACY_JSON_PATH).exists() {
            let mut board = Self::load_from_json(Path::new(LEGACY_JSON_PATH))?;
            board.bind_db_path(db_path);
            board.save(db_path)?;
            return Ok(board);
        }

        let highest_match_id = max_match_id_in_db(&conn)?;
        Ok(Self {
            players,
            matches,
            highest_match_id,
            db_path: Some(db_path.to_path_buf()),
        })
    }

    pub fn save(&self, db_path: &Path) -> Result<()> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("impossible de créer {}", parent.display()))?;
        }

        let mut conn = Connection::open(db_path)
            .with_context(|| format!("impossible d'ouvrir {}", db_path.display()))?;
        migrate(&conn)?;

        let tx = conn
            .transaction()
            .context("impossible de démarrer la transaction")?;

        // `tournament_match_rows.match_id` → `matches(id)`.
        // Le save réécrit les parties non-placeholder : détacher/rattacher
        // **directement** sur la table (pas la vue) pour éviter le trigger qui
        // recrée un to_be_played quand on met elo_match_id à NULL.
        let mut finished_tournament_match_ids: HashSet<i64> = HashSet::new();
        let elo_links: Vec<(i64, i64)> = {
            let exists: bool = tx
                .query_row(
                    "
                    SELECT 1 FROM sqlite_master
                    WHERE type = 'table' AND name = 'tournament_match_rows'
                    ",
                    [],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            if !exists {
                Vec::new()
            } else {
                {
                    let mut stmt = tx.prepare(
                        "
                        SELECT match_id FROM tournament_match_rows
                        WHERE match_id IS NOT NULL
                          AND status IN ('submitted', 'confirmed')
                        ",
                    )?;
                    let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
                    for row in rows {
                        finished_tournament_match_ids.insert(row?);
                    }
                }
                let mut stmt = tx.prepare(
                    "
                    SELECT t.id, t.match_id
                    FROM tournament_match_rows t
                    JOIN matches m ON m.id = t.match_id
                    WHERE COALESCE(m.status, '') != 'to_be_played'
                    ",
                )?;
                let rows =
                    stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
                let mut links = Vec::new();
                for row in rows {
                    links.push(row?);
                }
                drop(stmt);
                for (tournament_match_id, match_id) in &links {
                    tx.execute(
                        "
                        UPDATE tournament_match_rows
                        SET match_id = NULL
                        WHERE id = ?1 AND match_id = ?2
                        ",
                        params![tournament_match_id, match_id],
                    )?;
                }
                links
            }
        };

        // Un forfait peut clôturer un placeholder hors mémoire : ne pas l'effacer,
        // sinon le match de tournoi perd ses joueurs (« ? »).
        let board_match_ids: HashSet<i64> = self
            .matches
            .iter()
            .map(|record| record.id as i64)
            .collect();
        let preserve_linked_ids: Vec<i64> = elo_links
            .iter()
            .map(|(_, match_id)| *match_id)
            .filter(|match_id| !board_match_ids.contains(match_id))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        tx.execute("DELETE FROM match_reports", [])?;
        if preserve_linked_ids.is_empty() {
            tx.execute(
                "DELETE FROM matches WHERE COALESCE(status, '') != 'to_be_played'",
                [],
            )?;
        } else {
            let placeholders = preserve_linked_ids
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            tx.execute(
                &format!(
                    "
                    DELETE FROM matches
                    WHERE COALESCE(status, '') != 'to_be_played'
                      AND id NOT IN ({placeholders})
                    "
                ),
                [],
            )?;
        }

        // Si un placeholder `to_be_played` occupe un id que le board va réécrire
        // (ancien bug d'allocation), le retirer pour éviter UNIQUE(matches.id),
        // tout en préservant le lien tournoi pour le rattacher après INSERT.
        let mut placeholder_links: Vec<(i64, i64)> = Vec::new();
        {
            let board_ids: Vec<i64> = self.matches.iter().map(|record| record.id as i64).collect();
            if !board_ids.is_empty() {
                let exists: bool = tx
                    .query_row(
                        "
                        SELECT 1 FROM sqlite_master
                        WHERE type = 'table' AND name = 'tournament_match_rows'
                        ",
                        [],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                if exists {
                    let placeholders = board_ids
                        .iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let sql = format!(
                        "
                        SELECT t.id, t.match_id
                        FROM tournament_match_rows t
                        JOIN matches m ON m.id = t.match_id
                        WHERE COALESCE(m.status, '') = 'to_be_played'
                          AND t.match_id IN ({placeholders})
                        "
                    );
                    let mut stmt = tx.prepare(&sql)?;
                    let rows = stmt.query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                    })?;
                    for row in rows {
                        placeholder_links.push(row?);
                    }
                    drop(stmt);
                    for (tournament_match_id, match_id) in &placeholder_links {
                        tx.execute(
                            "
                            UPDATE tournament_match_rows
                            SET match_id = NULL
                            WHERE id = ?1 AND match_id = ?2
                            ",
                            params![tournament_match_id, match_id],
                        )?;
                    }
                }
                for id in &board_ids {
                    tx.execute(
                        "
                        DELETE FROM matches
                        WHERE id = ?1 AND COALESCE(status, '') = 'to_be_played'
                        ",
                        params![id],
                    )?;
                }
            }
        }

        let players_have_id: bool = tx
            .query_row(
                "SELECT 1 FROM pragma_table_info('players') WHERE name = 'id'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !players_have_id {
            tx.execute("DELETE FROM players", [])?;
        }

        let player_sql = if players_have_id {
            "
            INSERT INTO players (name_key, name, rating, wins, draws, losses, discord_username)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(name_key) DO UPDATE SET
                name = excluded.name,
                rating = excluded.rating,
                wins = excluded.wins,
                draws = excluded.draws,
                losses = excluded.losses,
                discord_username = excluded.discord_username
            "
        } else {
            "
            INSERT INTO players (name_key, name, rating, wins, draws, losses, discord_username)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "
        };
        if players_have_id {
            tx.execute(
                "CREATE TEMP TABLE players_kept (name_key TEXT PRIMARY KEY)",
                [],
            )?;
        }
        for (key, player) in &self.players {
            tx.execute(
                player_sql,
                params![
                    key,
                    player.name,
                    player.rating,
                    player.wins,
                    player.draws,
                    player.losses,
                    player.discord_username,
                ],
            )?;
            if players_have_id {
                tx.execute(
                    "INSERT OR IGNORE INTO players_kept (name_key) VALUES (?1)",
                    params![key],
                )?;
            }
        }
        if players_have_id {
            tx.execute(
                "
                DELETE FROM players
                WHERE name_key NOT IN (SELECT name_key FROM players_kept)
                  AND id NOT IN (SELECT player_id FROM tournament_registration_rows)
                  AND id NOT IN (SELECT player_id FROM tournament_player_rows)
                  AND id NOT IN (SELECT player_id FROM pool_player_rows)
                ",
                [],
            )?;
            tx.execute("DROP TABLE players_kept", [])?;
        }

        for record in &self.matches {
            let status = if finished_tournament_match_ids.contains(&(record.id as i64)) {
                MatchStatus::Completed.as_str()
            } else {
                record.status.as_str()
            };
            tx.execute(
                "
                INSERT INTO matches (
                    id, player1, player2, outcome,
                    player1_old, player1_new, player2_old, player2_new,
                    player1_objectives, player1_survivors,
                    player2_objectives, player2_survivors,
                    player1_army_id, player2_army_id,
                    scenario_id, scenario_other,
                    tournament_id, tournament_phase,
                    status,
                    player1_secondary_slugs, player2_secondary_slugs,
                    player1_chosen_secondary, player2_chosen_secondary,
                    lieutenant_winner, lieutenant_winner_choice, lieutenant_other_choice,
                    partie_step, created_by,
                    player1_army_list_code, player2_army_list_code,
                    player1_army_list_id, player2_army_list_id,
                    recorded_at, secondary_pool_slugs, counts_for_elo, scenario_url, adversaire,
                    client_uuid
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                    ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38
                )
                ",
                params![
                    record.id,
                    record.player1,
                    record.player2,
                    outcome_option_to_str(record.outcome),
                    record.player1_old,
                    record.player1_new,
                    record.player2_old,
                    record.player2_new,
                    record.player1_objectives,
                    record.player1_survivors,
                    record.player2_objectives,
                    record.player2_survivors,
                    record.player1_army_id,
                    record.player2_army_id,
                    record.scenario_id,
                    record.scenario_other,
                    record.tournament_id,
                    record.tournament_phase,
                    status,
                    encode_slug_list(record.player1_secondary_slugs.as_deref()),
                    encode_slug_list(record.player2_secondary_slugs.as_deref()),
                    record.player1_chosen_secondary,
                    record.player2_chosen_secondary,
                    record.lieutenant_winner,
                    record.lieutenant_winner_choice,
                    record.lieutenant_other_choice,
                    record.partie_step,
                    record.created_by,
                    record.player1_army_list_code,
                    record.player2_army_list_code,
                    record.player1_army_list_id,
                    record.player2_army_list_id,
                    record.recorded_at,
                    encode_slug_list(record.secondary_pool_slugs.as_deref()),
                    if record.counts_for_elo { 1 } else { 0 },
                    record.scenario_url,
                    record.adversaire,
                    record.client_uuid,
                ],
            )?;

            if let Some(report) = &record.player1_report {
                insert_match_report(&tx, record.id, &record.player1, report)?;
            }
            if let Some(report) = &record.player2_report {
                insert_match_report(&tx, record.id, &record.player2, report)?;
            }
        }

        let mut reattach = elo_links;
        reattach.extend(placeholder_links);
        for (tournament_match_id, elo_match_id) in reattach {
            let still_exists: bool = tx
                .query_row(
                    "SELECT 1 FROM matches WHERE id = ?1",
                    params![elo_match_id],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            if still_exists {
                tx.execute(
                    "
                    UPDATE tournament_match_rows
                    SET match_id = ?1
                    WHERE id = ?2
                    ",
                    params![elo_match_id, tournament_match_id],
                )?;
            }
        }

        tx.commit()
            .context("impossible de valider la transaction")?;
        Ok(())
    }

    fn load_from_json(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("impossible de lire {}", path.display()))?;
        let mut board: Self = serde_json::from_str(&content)
            .with_context(|| format!("fichier JSON invalide : {}", path.display()))?;
        board.resync_highest_from_matches();
        Ok(board)
    }

    fn bind_db_path(&mut self, db_path: &Path) {
        self.db_path = Some(db_path.to_path_buf());
        self.resync_highest_from_matches();
    }

    fn resync_highest_from_matches(&mut self) {
        let memory_max = self.matches.iter().map(|record| record.id).max().unwrap_or(0);
        self.highest_match_id = self.highest_match_id.max(memory_max);
    }

    /// Relit `MAX(matches.id)` en base (placeholders inclus) avant d'allouer un id.
    pub fn sync_highest_match_id(&mut self) -> Result<()> {
        let Some(db_path) = self.db_path.clone() else {
            self.resync_highest_from_matches();
            return Ok(());
        };
        if !db_path.exists() {
            self.resync_highest_from_matches();
            return Ok(());
        }
        let conn = Connection::open(&db_path)
            .with_context(|| format!("impossible d'ouvrir {}", db_path.display()))?;
        migrate(&conn)?;
        let db_max = max_match_id_in_db(&conn)?;
        self.highest_match_id = self.highest_match_id.max(db_max);
        self.resync_highest_from_matches();
        Ok(())
    }

    fn allocate_match_id(&mut self) -> Result<u64> {
        self.sync_highest_match_id()?;
        let next = self.highest_match_id + 1;
        self.highest_match_id = next;
        Ok(next)
    }

    pub fn add_player(&mut self, name: &str) -> Result<()> {
        self.insert_player(Player::new(name))
    }

    pub fn add_player_for_discord_username(
        &mut self,
        name: &str,
        discord_username: &str,
    ) -> Result<()> {
        if self.player_exists_for_discord_username(discord_username) {
            bail!("un joueur est déjà associé à ce pseudo Discord");
        }

        self.insert_player(Player::new_with_discord_username(name, discord_username))
    }

    fn insert_player(&mut self, player: Player) -> Result<()> {
        let key = normalize_name(&player.name);
        if self.players.contains_key(&key) {
            bail!("le joueur « {} » existe déjà", player.name);
        }

        if let Some(discord_username) = &player.discord_username {
            if self.player_exists_for_discord_username(discord_username) {
                bail!("un joueur est déjà associé à ce pseudo Discord");
            }
        }

        self.players.insert(key, player);
        Ok(())
    }

    pub fn player_exists_for_discord_username(&self, discord_username: &str) -> bool {
        self.players.values().any(|player| {
            player
                .discord_username
                .as_deref()
                .is_some_and(|stored| stored.eq_ignore_ascii_case(discord_username))
        })
    }

    pub fn get_player_by_discord_username(&self, discord_username: &str) -> Option<&Player> {
        self.players.values().find(|player| {
            player
                .discord_username
                .as_deref()
                .is_some_and(|stored| stored.eq_ignore_ascii_case(discord_username))
        })
    }

    pub fn link_player_to_discord_username(
        &mut self,
        player_name: &str,
        discord_username: Option<&str>,
    ) -> Result<()> {
        let key = normalize_name(player_name);
        if !self.players.contains_key(&key) {
            bail!("joueur introuvable : {}", player_name);
        }

        match discord_username
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            None => {
                self.players.get_mut(&key).unwrap().discord_username = None;
            }
            Some(username) => {
                for player in self.players.values_mut() {
                    if player
                        .discord_username
                        .as_deref()
                        .is_some_and(|stored| stored.eq_ignore_ascii_case(username))
                    {
                        player.discord_username = None;
                    }
                }
                self.players.get_mut(&key).unwrap().discord_username = Some(username.to_string());
            }
        }

        Ok(())
    }

    pub fn delete_unused_player(&mut self, name: &str) -> Result<Player> {
        let player = self.get_player(name)?.clone();
        let remaining = self.player_matches(&player.name, 1)?;
        if !remaining.is_empty() {
            bail!(
                "impossible de supprimer « {} » : des parties sont encore enregistrées",
                player.name
            );
        }

        self.players.remove(&normalize_name(&player.name));
        Ok(player)
    }

    pub fn get_player(&self, name: &str) -> Result<&Player> {
        let key = normalize_name(name);
        self.players
            .get(&key)
            .with_context(|| format!("joueur introuvable : {}", name))
    }

    pub fn get_player_mut(&mut self, name: &str) -> Result<&mut Player> {
        let key = normalize_name(name);
        self.players
            .get_mut(&key)
            .with_context(|| format!("joueur introuvable : {}", name))
    }

    pub fn record_match(
        &mut self,
        player1: &str,
        player2: &str,
        outcome: MatchOutcome,
        k_factor: f64,
        scores: MatchScores,
        player1_army_id: Option<u32>,
        player2_army_id: Option<u32>,
        scenario_id: Option<i64>,
        scenario_other: Option<String>,
        scenario_name: Option<String>,
    ) -> Result<MatchRecord> {
        let scores = scores.validate()?;
        if normalize_name(player1) == normalize_name(player2) {
            bail!("un joueur ne peut pas jouer contre lui-même");
        }

        let key1 = normalize_name(player1);
        let key2 = normalize_name(player2);

        if !self.players.contains_key(&key1) {
            bail!("joueur introuvable : {}", player1);
        }
        if !self.players.contains_key(&key2) {
            bail!("joueur introuvable : {}", player2);
        }

        let update = {
            let old1 = self.players.get(&key1).unwrap().rating;
            let old2 = self.players.get(&key2).unwrap().rating;
            let score1 = outcome.score_for_player1();
            let (new1, new2) = crate::elo::update_ratings(old1, old2, score1, k_factor);
            let score2 = match score1 {
                crate::elo::MatchScore::Win => crate::elo::MatchScore::Loss,
                crate::elo::MatchScore::Draw => crate::elo::MatchScore::Draw,
                crate::elo::MatchScore::Loss => crate::elo::MatchScore::Win,
            };
            let p1 = self.players.get_mut(&key1).unwrap();
            p1.rating = new1;
            p1.record_match(score1);
            let p2 = self.players.get_mut(&key2).unwrap();
            p2.rating = new2;
            p2.record_match(score2);
            crate::player::RatingUpdate {
                player1_old: old1,
                player1_new: new1,
                player2_old: old2,
                player2_new: new2,
            }
        };

        self.insert_match_record(
            &key1,
            &key2,
            outcome,
            update,
            scores,
            player1_army_id,
            player2_army_id,
            scenario_id,
            scenario_other,
            scenario_name,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    pub fn apply_match_update(
        &mut self,
        player1: &str,
        player2: &str,
        outcome: MatchOutcome,
        update: crate::player::RatingUpdate,
        scores: MatchScores,
        player1_army_id: Option<u32>,
        player2_army_id: Option<u32>,
        scenario_id: Option<i64>,
        scenario_other: Option<String>,
        scenario_name: Option<String>,
        tournament_id: Option<i64>,
        tournament_phase: Option<String>,
        tournament_name: Option<String>,
        player1_army_list_code: Option<String>,
        player2_army_list_code: Option<String>,
        player1_army_list_id: Option<i64>,
        player2_army_list_id: Option<i64>,
    ) -> Result<MatchRecord> {
        let scores = scores.validate()?;
        let key1 = normalize_name(player1);
        let key2 = normalize_name(player2);

        let p1 = self.players.get_mut(&key1).context("joueur introuvable")?;
        p1.rating = update.player1_new;
        p1.record_match(outcome.score_for_player1());

        let score2 = match outcome.score_for_player1() {
            crate::elo::MatchScore::Win => crate::elo::MatchScore::Loss,
            crate::elo::MatchScore::Draw => crate::elo::MatchScore::Draw,
            crate::elo::MatchScore::Loss => crate::elo::MatchScore::Win,
        };
        let p2 = self.players.get_mut(&key2).context("joueur introuvable")?;
        p2.rating = update.player2_new;
        p2.record_match(score2);

        self.insert_match_record(
            &key1,
            &key2,
            outcome,
            update,
            scores,
            player1_army_id,
            player2_army_id,
            scenario_id,
            scenario_other,
            scenario_name,
            tournament_id,
            tournament_phase,
            tournament_name,
            player1_army_list_code,
            player2_army_list_code,
            player1_army_list_id,
            player2_army_list_id,
        )
    }

    fn insert_match_record(
        &mut self,
        key1: &str,
        key2: &str,
        outcome: MatchOutcome,
        update: crate::player::RatingUpdate,
        scores: MatchScores,
        player1_army_id: Option<u32>,
        player2_army_id: Option<u32>,
        scenario_id: Option<i64>,
        scenario_other: Option<String>,
        scenario_name: Option<String>,
        tournament_id: Option<i64>,
        tournament_phase: Option<String>,
        tournament_name: Option<String>,
        player1_army_list_code: Option<String>,
        player2_army_list_code: Option<String>,
        player1_army_list_id: Option<i64>,
        player2_army_list_id: Option<i64>,
    ) -> Result<MatchRecord> {
        let next_id = self.allocate_match_id()?;

        let mut record = MatchRecord::from_update(
            next_id,
            self.players.get(key1).unwrap().name.clone(),
            self.players.get(key2).unwrap().name.clone(),
            outcome,
            update,
            scores,
            player1_army_id,
            player2_army_id,
            scenario_id,
            scenario_other,
            scenario_name,
            tournament_id,
            tournament_phase,
            tournament_name,
            now_unix(),
        );
        record.player1_army_list_code = player1_army_list_code;
        record.player2_army_list_code = player2_army_list_code;
        record.player1_army_list_id = player1_army_list_id;
        record.player2_army_list_id = player2_army_list_id;

        self.matches.insert(0, record.clone());

        Ok(record)
    }

    pub fn recent_matches(&self, limit: usize) -> Vec<&MatchRecord> {
        self.matches.iter().take(limit).collect()
    }

    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// Nombre de matchs visibles publiquement.
    pub fn listed_match_count(&self, hidden_ids: &HashSet<u64>) -> usize {
        self.matches
            .iter()
            .filter(|record| !hidden_ids.contains(&record.id))
            .count()
    }

    pub fn get_match(&self, id: u64) -> Option<&MatchRecord> {
        self.matches.iter().find(|record| record.id == id)
    }

    pub fn get_match_by_client_uuid(&self, client_uuid: &str) -> Option<&MatchRecord> {
        let Ok(uuid) = crate::match_record::normalize_client_uuid(client_uuid) else {
            return None;
        };
        self.matches
            .iter()
            .find(|record| record.client_uuid.as_deref() == Some(uuid.as_str()))
    }

    pub fn delete_match(&mut self, id: u64) -> Result<MatchRecord> {
        self.delete_match_with_options(id, false)
    }

    /// `allow_tournament_orphan` : autorise la suppression d'une partie qui a un
    /// `tournament_id` mais n'est plus rattachée à un match de tournoi (doublon FK).
    pub fn delete_match_with_options(
        &mut self,
        id: u64,
        allow_tournament_orphan: bool,
    ) -> Result<MatchRecord> {
        let index = self
            .matches
            .iter()
            .position(|record| record.id == id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        if self.matches[index].tournament_id.is_some() && !allow_tournament_orphan {
            bail!("impossible de supprimer un match lié à un tournoi");
        }

        let record = self.matches.remove(index);

        // Les parties en cours ou amicales n'ont pas impacté l'ELO.
        if record.status == MatchStatus::InProgress
            || record.outcome.is_none()
            || !record.counts_for_elo
        {
            return Ok(record);
        }

        let outcome = record
            .outcome
            .expect("outcome présent pour un match terminé");
        let key1 = normalize_name(&record.player1);
        let key2 = normalize_name(&record.player2);

        {
            let p1 = self
                .players
                .get_mut(&key1)
                .with_context(|| format!("joueur introuvable : {}", record.player1))?;
            p1.rating = record.player1_old;
            adjust_player_match_count(p1, outcome.score_for_player1(), -1);
        }

        {
            let score2 = match outcome.score_for_player1() {
                crate::elo::MatchScore::Win => crate::elo::MatchScore::Loss,
                crate::elo::MatchScore::Draw => crate::elo::MatchScore::Draw,
                crate::elo::MatchScore::Loss => crate::elo::MatchScore::Win,
            };
            let p2 = self
                .players
                .get_mut(&key2)
                .with_context(|| format!("joueur introuvable : {}", record.player2))?;
            p2.rating = record.player2_old;
            adjust_player_match_count(p2, score2, -1);
        }

        Ok(record)
    }

    pub fn start_match(
        &mut self,
        player1: &str,
        player2: &str,
        player1_army_id: u32,
        player2_army_id: u32,
        created_by: &str,
        player1_secondary_slugs: Vec<String>,
        player2_secondary_slugs: Vec<String>,
        counts_for_elo: bool,
    ) -> Result<MatchRecord> {
        self.start_match_with_adversaire(
            player1,
            player2,
            player1_army_id,
            player2_army_id,
            created_by,
            player1_secondary_slugs,
            player2_secondary_slugs,
            counts_for_elo,
            None,
        )
    }

    pub fn start_match_with_adversaire(
        &mut self,
        player1: &str,
        player2: &str,
        player1_army_id: u32,
        player2_army_id: u32,
        created_by: &str,
        player1_secondary_slugs: Vec<String>,
        player2_secondary_slugs: Vec<String>,
        counts_for_elo: bool,
        adversaire: Option<&str>,
    ) -> Result<MatchRecord> {
        self.start_match_with_tournament(
            player1,
            player2,
            player1_army_id,
            player2_army_id,
            created_by,
            player1_secondary_slugs,
            player2_secondary_slugs,
            counts_for_elo,
            None,
            None,
            None,
            None,
            adversaire,
            None,
        )
    }

    pub fn start_match_with_tournament(
        &mut self,
        player1: &str,
        player2: &str,
        player1_army_id: u32,
        player2_army_id: u32,
        created_by: &str,
        player1_secondary_slugs: Vec<String>,
        player2_secondary_slugs: Vec<String>,
        counts_for_elo: bool,
        tournament_id: Option<i64>,
        tournament_phase: Option<String>,
        scenario_id: Option<i64>,
        scenario_name: Option<String>,
        adversaire: Option<&str>,
        client_uuid: Option<String>,
    ) -> Result<MatchRecord> {
        let client_uuid = match client_uuid {
            Some(value) => Some(crate::match_record::normalize_client_uuid(&value)?),
            None => None,
        };
        if let Some(uuid) = client_uuid.as_deref() {
            if self
                .matches
                .iter()
                .any(|record| record.client_uuid.as_deref() == Some(uuid))
            {
                bail!("une partie existe déjà avec cet identifiant");
            }
        }
        let guest = adversaire
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        let opponent_label = guest.as_deref().unwrap_or(player2);
        if normalize_name(player1) == normalize_name(opponent_label) {
            bail!("un joueur ne peut pas jouer contre lui-même");
        }
        if guest.is_some() && counts_for_elo {
            bail!("un match classé requiert un adversaire inscrit");
        }
        let defer_secondaries =
            player1_secondary_slugs.is_empty() && player2_secondary_slugs.is_empty();
        if !defer_secondaries
            && (player1_secondary_slugs.len() != 3 || player2_secondary_slugs.len() != 3)
        {
            bail!(
                "chaque joueur doit recevoir exactement 3 objectifs secondaires, ou aucun (saisie manuelle)"
            );
        }
        let key1 = normalize_name(player1);
        if !self.players.contains_key(&key1) {
            bail!("joueur introuvable : {}", player1);
        }
        let key2 = normalize_name(player2);
        let (player2_name, rating2) = if guest.is_some() {
            (opponent_label.to_string(), 0.0)
        } else {
            if !self.players.contains_key(&key2) {
                bail!("joueur introuvable : {}", player2);
            }
            let player = self.players.get(&key2).unwrap();
            (player.name.clone(), player.rating)
        };

        let rating1 = self.players.get(&key1).unwrap().rating;
        let next_id = self.allocate_match_id()?;

        let has_scenario = scenario_id.is_some();
        let record = MatchRecord {
            id: next_id,
            player1: self.players.get(&key1).unwrap().name.clone(),
            player2: player2_name,
            status: MatchStatus::InProgress,
            outcome: None,
            player1_old: rating1,
            player1_new: rating1,
            player2_old: rating2,
            player2_new: rating2,
            player1_objectives: 0,
            player1_survivors: 0,
            player2_objectives: 0,
            player2_survivors: 0,
            player1_army_id: Some(player1_army_id),
            player2_army_id: Some(player2_army_id),
            scenario_id,
            scenario_other: None,
            scenario_url: None,
            scenario_name,
            tournament_id,
            tournament_phase,
            tournament_name: None,
            tournament_pool_name: None,
            tournament_pool_id: None,
            player1_report: None,
            player2_report: None,
            player1_army_list_code: None,
            player2_army_list_code: None,
            player1_army_list_id: None,
            player2_army_list_id: None,
            player1_secondary_slugs: if defer_secondaries {
                None
            } else {
                Some(player1_secondary_slugs)
            },
            player2_secondary_slugs: if defer_secondaries {
                None
            } else {
                Some(player2_secondary_slugs)
            },
            secondary_pool_slugs: None,
            player1_chosen_secondary: None,
            player2_chosen_secondary: None,
            lieutenant_winner: None,
            lieutenant_winner_choice: None,
            lieutenant_other_choice: None,
            partie_step: Some(if has_scenario {
                "secondaires".to_string()
            } else {
                "scenario".to_string()
            }),
            created_by: Some(created_by.to_string()),
            counts_for_elo,
            adversaire: guest,
            client_uuid,
            recorded_at: now_unix(),
        };

        self.matches.insert(0, record.clone());
        Ok(record)
    }

    pub fn set_match_tournament_context(
        &mut self,
        match_id: u64,
        tournament_name: Option<String>,
        tournament_pool_name: Option<String>,
    ) {
        let Some(record) = self.matches.iter_mut().find(|record| record.id == match_id) else {
            return;
        };
        if tournament_name
            .as_ref()
            .is_some_and(|name| !name.trim().is_empty())
        {
            record.tournament_name = tournament_name;
        }
        if tournament_pool_name
            .as_ref()
            .is_some_and(|name| !name.trim().is_empty())
        {
            record.tournament_pool_name = tournament_pool_name;
        }
    }

    pub fn update_in_progress_match(
        &mut self,
        id: u64,
        update: InProgressMatchUpdate,
    ) -> Result<MatchRecord> {
        let record = self
            .matches
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        if record.status != MatchStatus::InProgress {
            bail!("ce match n'est plus en cours");
        }

        if let Some(scenario_id) = update.scenario_id {
            record.scenario_id = Some(scenario_id);
            record.scenario_other = None;
            record.scenario_url = None;
        }
        if let Some(scenario_other) = update.scenario_other {
            let trimmed = scenario_other.trim().to_string();
            if trimmed.is_empty() {
                record.scenario_other = None;
            } else {
                record.scenario_other = Some(trimmed);
                record.scenario_id = None;
            }
        }
        if let Some(scenario_name) = update.scenario_name {
            record.scenario_name = scenario_name;
        }
        if let Some(scenario_url) = update.scenario_url {
            let trimmed = scenario_url.trim().to_string();
            record.scenario_url = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        }
        if update.clear_secondary_draws {
            let p1_len = record.player1_secondary_slugs.as_ref().map(|s| s.len());
            let p2_len = record.player2_secondary_slugs.as_ref().map(|s| s.len());
            // Ne pas effacer un draft Combat de l'Esprit déjà figé (souvent ≠ 3 cartes).
            let looks_like_initial_draw =
                matches!((p1_len, p2_len), (None, None) | (Some(3), Some(3)));
            if looks_like_initial_draw {
                record.player1_secondary_slugs = None;
                record.player2_secondary_slugs = None;
                record.player1_chosen_secondary = None;
                record.player2_chosen_secondary = None;
                record.secondary_pool_slugs = None;
            }
        }
        if let Some(slugs) = update.player1_secondary_slugs {
            if record.player1_secondary_slugs.is_some() {
                bail!("les secondaires du joueur 1 sont déjà figés");
            }
            record.player1_secondary_slugs = Some(slugs);
        }
        if let Some(slugs) = update.player2_secondary_slugs {
            if record.player2_secondary_slugs.is_some() {
                bail!("les secondaires du joueur 2 sont déjà figés");
            }
            record.player2_secondary_slugs = Some(slugs);
        }
        if let Some(slugs) = update.secondary_pool_slugs {
            if record.secondary_pool_slugs.is_some() {
                bail!("le deck de secondaires est déjà figé");
            }
            record.secondary_pool_slugs = Some(slugs);
        }
        if let Some(chosen) = update.player1_chosen_secondary {
            record.player1_chosen_secondary = chosen;
        }
        if let Some(chosen) = update.player2_chosen_secondary {
            record.player2_chosen_secondary = chosen;
        }
        if let Some(winner) = update.lieutenant_winner {
            record.lieutenant_winner = Some(winner);
        }
        if let Some(choice) = update.lieutenant_winner_choice {
            record.lieutenant_winner_choice = Some(choice);
        }
        if let Some(choice) = update.lieutenant_other_choice {
            record.lieutenant_other_choice = Some(choice);
        }
        if let Some(step) = update.partie_step {
            record.partie_step = Some(step);
        }

        Ok(record.clone())
    }

    /// Applique un snapshot hors ligne sur une partie en cours (source de vérité client).
    /// N’accepte pas les matchs de coupe : ceux-ci se saisissent uniquement en ligne.
    pub fn apply_offline_partie_snapshot(
        &mut self,
        id: u64,
        update: InProgressMatchUpdate,
    ) -> Result<MatchRecord> {
        let record = self
            .matches
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        if record.status != MatchStatus::InProgress {
            bail!("ce match n'est plus en cours");
        }
        if record.tournament_id.is_some() {
            bail!("les parties de coupe se saisissent uniquement en ligne");
        }

        if let Some(scenario_id) = update.scenario_id {
            record.scenario_id = Some(scenario_id);
            record.scenario_other = None;
            record.scenario_url = None;
        }
        if let Some(scenario_other) = update.scenario_other {
            let trimmed = scenario_other.trim().to_string();
            if trimmed.is_empty() {
                record.scenario_other = None;
            } else {
                record.scenario_other = Some(trimmed);
                record.scenario_id = None;
            }
        }
        if let Some(scenario_name) = update.scenario_name {
            record.scenario_name = scenario_name;
        }
        if let Some(scenario_url) = update.scenario_url {
            let trimmed = scenario_url.trim().to_string();
            record.scenario_url = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        }
        if update.clear_secondary_draws {
            record.player1_secondary_slugs = None;
            record.player2_secondary_slugs = None;
            record.player1_chosen_secondary = None;
            record.player2_chosen_secondary = None;
            record.secondary_pool_slugs = None;
        }
        if let Some(slugs) = update.player1_secondary_slugs {
            record.player1_secondary_slugs = Some(slugs);
        }
        if let Some(slugs) = update.player2_secondary_slugs {
            record.player2_secondary_slugs = Some(slugs);
        }
        if let Some(slugs) = update.secondary_pool_slugs {
            record.secondary_pool_slugs = Some(slugs);
        }
        if let Some(chosen) = update.player1_chosen_secondary {
            record.player1_chosen_secondary = chosen;
        }
        if let Some(chosen) = update.player2_chosen_secondary {
            record.player2_chosen_secondary = chosen;
        }
        if let Some(winner) = update.lieutenant_winner {
            record.lieutenant_winner = Some(winner);
        }
        if let Some(choice) = update.lieutenant_winner_choice {
            record.lieutenant_winner_choice = Some(choice);
        }
        if let Some(choice) = update.lieutenant_other_choice {
            record.lieutenant_other_choice = Some(choice);
        }
        if let Some(step) = update.partie_step {
            record.partie_step = Some(step);
        }

        Ok(record.clone())
    }

    pub fn complete_match(
        &mut self,
        id: u64,
        outcome: MatchOutcome,
        k_factor: f64,
        scores: MatchScores,
    ) -> Result<MatchRecord> {
        let scores = scores.validate()?;
        let index = self
            .matches
            .iter()
            .position(|record| record.id == id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        if self.matches[index].status != MatchStatus::InProgress {
            bail!("ce match n'est pas en cours");
        }

        let key1 = normalize_name(&self.matches[index].player1.clone());
        let key2 = normalize_name(&self.matches[index].player2.clone());
        let counts_for_elo = self.matches[index].counts_for_elo;
        let is_guest = self.matches[index].is_guest_opponent();

        let update = {
            let old1 = self.players.get(&key1).unwrap().rating;
            let old2 = if is_guest {
                0.0
            } else {
                self.players
                    .get(&key2)
                    .with_context(|| {
                        format!("joueur introuvable : {}", self.matches[index].player2)
                    })?
                    .rating
            };
            if counts_for_elo {
                if is_guest {
                    bail!("un match classé requiert un adversaire inscrit");
                }
                let score1 = outcome.score_for_player1();
                let (new1, new2) = crate::elo::update_ratings(old1, old2, score1, k_factor);
                let score2 = match score1 {
                    crate::elo::MatchScore::Win => crate::elo::MatchScore::Loss,
                    crate::elo::MatchScore::Draw => crate::elo::MatchScore::Draw,
                    crate::elo::MatchScore::Loss => crate::elo::MatchScore::Win,
                };
                let p1 = self.players.get_mut(&key1).unwrap();
                p1.rating = new1;
                p1.record_match(score1);
                let p2 = self.players.get_mut(&key2).unwrap();
                p2.rating = new2;
                p2.record_match(score2);
                crate::player::RatingUpdate {
                    player1_old: old1,
                    player1_new: new1,
                    player2_old: old2,
                    player2_new: new2,
                }
            } else {
                crate::player::RatingUpdate {
                    player1_old: old1,
                    player1_new: old1,
                    player2_old: old2,
                    player2_new: old2,
                }
            }
        };

        let record = &mut self.matches[index];
        record.status = MatchStatus::Completed;
        record.outcome = Some(outcome);
        record.player1_old = update.player1_old;
        record.player1_new = update.player1_new;
        record.player2_old = update.player2_old;
        record.player2_new = update.player2_new;
        record.player1_objectives = scores.player1_objectives;
        record.player1_survivors = scores.player1_survivors;
        record.player2_objectives = scores.player2_objectives;
        record.player2_survivors = scores.player2_survivors;
        record.partie_step = Some("resultat".to_string());
        record.recorded_at = now_unix();

        Ok(record.clone())
    }

    /// Ferme une partie de tournoi encore ouverte, sans toucher à l'Elo.
    /// La ligne reste en base : c'est elle qui porte les noms des joueurs.
    pub fn seal_linked_forfeit(
        &mut self,
        id: u64,
        outcome: Option<MatchOutcome>,
        scores: MatchScores,
    ) -> bool {
        let Some(record) = self.matches.iter_mut().find(|record| record.id == id) else {
            return false;
        };
        if record.status != MatchStatus::InProgress || record.counts_for_elo {
            return false;
        }
        record.status = MatchStatus::Completed;
        record.outcome = outcome;
        record.player1_objectives = scores.player1_objectives;
        record.player1_survivors = scores.player1_survivors;
        record.player2_objectives = scores.player2_objectives;
        record.player2_survivors = scores.player2_survivors;
        record.counts_for_elo = false;
        record.partie_step = Some("resultat".to_string());
        true
    }

    /// Retire une partie non classée de la mémoire, sans l'effacer de la base.
    /// Sert à l'annulation d'un forfait : la ligne redevient un placeholder.
    pub fn forget_unranked_match(&mut self, id: u64) -> bool {
        let Some(index) = self.matches.iter().position(|record| record.id == id) else {
            return false;
        };
        if self.matches[index].counts_for_elo {
            return false;
        }
        self.matches.remove(index);
        true
    }

    /// Corrige le score d'un match terminé (hors tournoi). Ajuste ELO / V-N-D si besoin.
    pub fn correct_match(
        &mut self,
        id: u64,
        outcome: MatchOutcome,
        k_factor: f64,
        scores: MatchScores,
    ) -> Result<MatchRecord> {
        let scores = scores.validate()?;
        let index = self
            .matches
            .iter()
            .position(|record| record.id == id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        if self.matches[index].status != MatchStatus::Completed {
            bail!("seuls les matchs terminés peuvent être corrigés");
        }
        if self.matches[index].tournament_id.is_some() {
            bail!("corrigez ce match depuis la page du tournoi");
        }

        let old_outcome = self.matches[index]
            .outcome
            .context("résultat manquant sur le match")?;
        let key1 = normalize_name(&self.matches[index].player1.clone());
        let key2 = normalize_name(&self.matches[index].player2.clone());
        let counts_for_elo = self.matches[index].counts_for_elo;
        let rating_old1 = self.matches[index].player1_old;
        let rating_old2 = self.matches[index].player2_old;
        let rating_new1 = self.matches[index].player1_new;
        let rating_new2 = self.matches[index].player2_new;

        let update = if counts_for_elo {
            {
                let p1 = self.players.get_mut(&key1).context("joueur introuvable")?;
                p1.rating -= rating_new1 - rating_old1;
                adjust_player_match_count(p1, old_outcome.score_for_player1(), -1);
            }
            {
                let score2 = match old_outcome.score_for_player1() {
                    crate::elo::MatchScore::Win => crate::elo::MatchScore::Loss,
                    crate::elo::MatchScore::Draw => crate::elo::MatchScore::Draw,
                    crate::elo::MatchScore::Loss => crate::elo::MatchScore::Win,
                };
                let p2 = self.players.get_mut(&key2).context("joueur introuvable")?;
                p2.rating -= rating_new2 - rating_old2;
                adjust_player_match_count(p2, score2, -1);
            }

            let score1 = outcome.score_for_player1();
            let (new1, new2) =
                crate::elo::update_ratings(rating_old1, rating_old2, score1, k_factor);
            {
                let p1 = self.players.get_mut(&key1).unwrap();
                p1.rating += new1 - rating_old1;
                p1.record_match(score1);
            }
            {
                let score2 = match score1 {
                    crate::elo::MatchScore::Win => crate::elo::MatchScore::Loss,
                    crate::elo::MatchScore::Draw => crate::elo::MatchScore::Draw,
                    crate::elo::MatchScore::Loss => crate::elo::MatchScore::Win,
                };
                let p2 = self.players.get_mut(&key2).unwrap();
                p2.rating += new2 - rating_old2;
                p2.record_match(score2);
            }
            crate::player::RatingUpdate {
                player1_old: rating_old1,
                player1_new: new1,
                player2_old: rating_old2,
                player2_new: new2,
            }
        } else {
            crate::player::RatingUpdate {
                player1_old: rating_old1,
                player1_new: rating_old1,
                player2_old: rating_old2,
                player2_new: rating_old2,
            }
        };

        let record = &mut self.matches[index];
        record.outcome = Some(outcome);
        record.player1_old = update.player1_old;
        record.player1_new = update.player1_new;
        record.player2_old = update.player2_old;
        record.player2_new = update.player2_new;
        record.player1_objectives = scores.player1_objectives;
        record.player1_survivors = scores.player1_survivors;
        record.player2_objectives = scores.player2_objectives;
        record.player2_survivors = scores.player2_survivors;

        Ok(record.clone())
    }

    /// Met à jour uniquement les champs résultat d'un match (sans toucher aux joueurs).
    pub fn patch_match_result_fields(
        &mut self,
        match_id: u64,
        outcome: MatchOutcome,
        update: crate::player::RatingUpdate,
        scores: MatchScores,
    ) -> Result<MatchRecord> {
        let scores = scores.validate()?;
        let index = self
            .matches
            .iter()
            .position(|record| record.id == match_id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        let record = &mut self.matches[index];
        record.status = MatchStatus::Completed;
        record.outcome = Some(outcome);
        record.player1_old = update.player1_old;
        record.player1_new = update.player1_new;
        record.player2_old = update.player2_old;
        record.player2_new = update.player2_new;
        record.player1_objectives = scores.player1_objectives;
        record.player1_survivors = scores.player1_survivors;
        record.player2_objectives = scores.player2_objectives;
        record.player2_survivors = scores.player2_survivors;

        Ok(record.clone())
    }

    /// Applique un résultat tournoi (ELO déjà calculé) sur une partie liée existante.
    pub fn apply_tournament_elo_to_existing_match(
        &mut self,
        match_id: u64,
        outcome: MatchOutcome,
        update: crate::player::RatingUpdate,
        scores: MatchScores,
        tournament_id: Option<i64>,
        tournament_phase: Option<String>,
        tournament_name: Option<String>,
        player1_army_list_code: Option<String>,
        player2_army_list_code: Option<String>,
        scenario_id: Option<i64>,
        scenario_other: Option<String>,
        scenario_name: Option<String>,
        player1_army_id: Option<u32>,
        player2_army_id: Option<u32>,
        player1_army_list_id: Option<i64>,
        player2_army_list_id: Option<i64>,
    ) -> Result<MatchRecord> {
        let scores = scores.validate()?;
        let index = self
            .matches
            .iter()
            .position(|record| record.id == match_id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        let key1 = normalize_name(&self.matches[index].player1.clone());
        let key2 = normalize_name(&self.matches[index].player2.clone());

        // N'applique l'ELO joueur qu'une seule fois.
        let already_applied = self.matches[index].status == MatchStatus::Completed
            && self.matches[index].counts_for_elo
            && (self.matches[index].player1_new != self.matches[index].player1_old
                || self.matches[index].player2_new != self.matches[index].player2_old);

        if !already_applied {
            let p1 = self.players.get_mut(&key1).context("joueur introuvable")?;
            p1.rating = update.player1_new;
            p1.record_match(outcome.score_for_player1());

            let score2 = match outcome.score_for_player1() {
                crate::elo::MatchScore::Win => crate::elo::MatchScore::Loss,
                crate::elo::MatchScore::Draw => crate::elo::MatchScore::Draw,
                crate::elo::MatchScore::Loss => crate::elo::MatchScore::Win,
            };
            let p2 = self.players.get_mut(&key2).context("joueur introuvable")?;
            p2.rating = update.player2_new;
            p2.record_match(score2);
        }

        let record = &mut self.matches[index];
        record.status = MatchStatus::Completed;
        record.outcome = Some(outcome);
        record.player1_old = update.player1_old;
        record.player1_new = update.player1_new;
        record.player2_old = update.player2_old;
        record.player2_new = update.player2_new;
        record.player1_objectives = scores.player1_objectives;
        record.player1_survivors = scores.player1_survivors;
        record.player2_objectives = scores.player2_objectives;
        record.player2_survivors = scores.player2_survivors;
        record.counts_for_elo = true;
        record.tournament_id = tournament_id.or(record.tournament_id);
        record.tournament_phase = tournament_phase.or_else(|| record.tournament_phase.clone());
        record.tournament_name = tournament_name.or_else(|| record.tournament_name.clone());
        if player1_army_list_code.is_some() {
            record.player1_army_list_code = player1_army_list_code;
        }
        if player2_army_list_code.is_some() {
            record.player2_army_list_code = player2_army_list_code;
        }
        if player1_army_list_id.is_some() {
            record.player1_army_list_id = player1_army_list_id;
        }
        if player2_army_list_id.is_some() {
            record.player2_army_list_id = player2_army_list_id;
        }
        if scenario_id.is_some() {
            record.scenario_id = scenario_id;
        }
        if scenario_other.is_some() {
            record.scenario_other = scenario_other;
        }
        if scenario_name.is_some() {
            record.scenario_name = scenario_name;
        }
        if player1_army_id.is_some() {
            record.player1_army_id = player1_army_id;
        }
        if player2_army_id.is_some() {
            record.player2_army_id = player2_army_id;
        }
        record.partie_step = Some("resultat".to_string());
        record.recorded_at = now_unix();

        Ok(record.clone())
    }

    pub fn in_progress_matches(&self) -> Vec<&MatchRecord> {
        self.matches
            .iter()
            .filter(|record| record.status == MatchStatus::InProgress)
            .collect()
    }

    pub fn in_progress_matches_for_player(&self, player_name: &str) -> Vec<&MatchRecord> {
        let key = normalize_name(player_name);
        self.matches
            .iter()
            .filter(|record| {
                record.status == MatchStatus::InProgress
                    && (normalize_name(&record.player1) == key
                        || normalize_name(&record.player2) == key)
            })
            .collect()
    }

    pub fn update_match_report(
        &mut self,
        id: u64,
        player_name: &str,
        body_md: &str,
        status: ReportStatus,
    ) -> Result<MatchRecord> {
        let key = normalize_name(player_name);
        let now = now_unix();
        let next_report_id = self.next_report_id();
        let record = self
            .matches
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        if record.status != MatchStatus::Completed {
            bail!("le rapport n'est disponible qu'une fois le match terminé");
        }

        if status == ReportStatus::Published && body_md.trim().is_empty() {
            bail!("le rapport ne peut pas être vide");
        }

        let report = |existing: &Option<MatchReport>| {
            let published_at = if status == ReportStatus::Published {
                if existing
                    .as_ref()
                    .is_some_and(|report| report.status == ReportStatus::Published)
                {
                    existing
                        .as_ref()
                        .and_then(|report| report.published_at)
                        .or(Some(now))
                } else {
                    Some(now)
                }
            } else {
                existing.as_ref().and_then(|report| report.published_at)
            };
            MatchReport {
                id: existing.as_ref().map(|r| r.id).unwrap_or(next_report_id),
                body_md: body_md.to_string(),
                status,
                published_at,
                created_at: existing.as_ref().map(|r| r.created_at).unwrap_or(now),
                updated_at: now,
            }
        };

        if normalize_name(&record.player1) == key {
            record.player1_report = Some(report(&record.player1_report));
        } else if normalize_name(&record.player2) == key {
            record.player2_report = Some(report(&record.player2_report));
        } else {
            bail!("ce joueur ne participe pas à ce match");
        }

        Ok(record.clone())
    }

    pub fn recent_published_reports(
        &self,
        limit: usize,
        offset: usize,
    ) -> (Vec<RecentMatchReport>, usize) {
        let mut items = Vec::new();
        for record in &self.matches {
            push_recent_report(&mut items, record, true);
            push_recent_report(&mut items, record, false);
        }
        items.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.published_at.cmp(&a.published_at))
                .then_with(|| b.report_id.cmp(&a.report_id))
        });
        let total = items.len();
        let page = items.into_iter().skip(offset).take(limit).collect();
        (page, total)
    }

    fn next_report_id(&self) -> i64 {
        self.matches
            .iter()
            .flat_map(|record| {
                [
                    record.player1_report.as_ref().map(|r| r.id),
                    record.player2_report.as_ref().map(|r| r.id),
                ]
            })
            .flatten()
            .max()
            .unwrap_or(0)
            + 1
    }

    pub fn update_match_army_list(
        &mut self,
        id: u64,
        player_name: &str,
        army_list_id: i64,
        army_list_code: &str,
        army_id: u32,
    ) -> Result<MatchRecord> {
        self.update_match_army_list_inner(
            id,
            player_name,
            army_list_id,
            army_list_code,
            army_id,
            false,
        )
    }

    /// Correction admin d'un match de tournoi déjà validé : autorise le changement de liste.
    pub fn force_update_match_army_list(
        &mut self,
        id: u64,
        player_name: &str,
        army_list_id: i64,
        army_list_code: &str,
        army_id: u32,
    ) -> Result<MatchRecord> {
        self.update_match_army_list_inner(
            id,
            player_name,
            army_list_id,
            army_list_code,
            army_id,
            true,
        )
    }

    fn update_match_army_list_inner(
        &mut self,
        id: u64,
        player_name: &str,
        army_list_id: i64,
        army_list_code: &str,
        army_id: u32,
        allow_completed_tournament: bool,
    ) -> Result<MatchRecord> {
        let key = normalize_name(player_name);
        let record = self
            .matches
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or_else(|| anyhow::anyhow!("match introuvable"))?;

        if record.tournament_id.is_some()
            && record.status != MatchStatus::InProgress
            && !allow_completed_tournament
        {
            bail!("les listes d'un match de tournoi sont figées à la validation du résultat");
        }

        if normalize_name(&record.player1) == key {
            record.player1_army_list_id = Some(army_list_id);
            record.player1_army_list_code = Some(army_list_code.to_string());
            record.player1_army_id = Some(army_id);
        } else if normalize_name(&record.player2) == key {
            record.player2_army_list_id = Some(army_list_id);
            record.player2_army_list_code = Some(army_list_code.to_string());
            record.player2_army_id = Some(army_id);
        } else {
            bail!("ce joueur ne participe pas à ce match");
        }

        Ok(record.clone())
    }

    pub fn recent_matches_page(
        &self,
        limit: usize,
        offset: usize,
        hidden_ids: &HashSet<u64>,
    ) -> Vec<&MatchRecord> {
        self.matches
            .iter()
            .filter(|record| !hidden_ids.contains(&record.id))
            .skip(offset)
            .take(limit)
            .collect()
    }

    pub fn player_matches(&self, name: &str, limit: usize) -> Result<Vec<&MatchRecord>> {
        self.player_matches_excluding(name, limit, &HashSet::new())
    }

    pub fn player_matches_excluding(
        &self,
        name: &str,
        limit: usize,
        hidden_ids: &HashSet<u64>,
    ) -> Result<Vec<&MatchRecord>> {
        let key = normalize_name(name);
        if !self.players.contains_key(&key) {
            bail!("joueur introuvable : {}", name);
        }

        Ok(self
            .matches
            .iter()
            .filter(|record| {
                !hidden_ids.contains(&record.id)
                    && (normalize_name(&record.player1) == key
                        || normalize_name(&record.player2) == key)
            })
            .take(limit)
            .collect())
    }

    pub fn player_top_armies(&self, name: &str, limit: usize) -> Result<Vec<PlayerArmyUsage>> {
        let key = normalize_name(name);
        if !self.players.contains_key(&key) {
            bail!("joueur introuvable : {}", name);
        }

        let mut stats: HashMap<u32, (u32, u64)> = HashMap::new();

        for record in &self.matches {
            if record.status != MatchStatus::Completed || !record.counts_for_elo {
                continue;
            }
            let army_id = if normalize_name(&record.player1) == key {
                record.player1_army_id
            } else if normalize_name(&record.player2) == key {
                record.player2_army_id
            } else {
                None
            };

            let Some(army_id) = army_id else {
                continue;
            };

            let entry = stats.entry(army_id).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.max(record.recorded_at);
        }

        let mut top: Vec<PlayerArmyUsage> = stats
            .into_iter()
            .map(|(army_id, (matches, last_played_at))| PlayerArmyUsage {
                army_id,
                matches,
                last_played_at,
            })
            .collect();

        top.sort_by(|left, right| {
            right
                .matches
                .cmp(&left.matches)
                .then_with(|| right.last_played_at.cmp(&left.last_played_at))
        });
        top.truncate(limit);

        Ok(top)
    }

    pub fn player_army_match_count(&self, name: &str, army_id: u32) -> u32 {
        let key = normalize_name(name);
        self.matches
            .iter()
            .filter(|record| {
                if record.status != MatchStatus::Completed || !record.counts_for_elo {
                    return false;
                }
                let player_army = if normalize_name(&record.player1) == key {
                    record.player1_army_id
                } else if normalize_name(&record.player2) == key {
                    record.player2_army_id
                } else {
                    None
                };
                player_army == Some(army_id)
            })
            .count() as u32
    }

    pub fn player_army_stats(&self, name: &str) -> Result<Vec<PlayerArmyStats>> {
        let key = normalize_name(name);
        if !self.players.contains_key(&key) {
            bail!("joueur introuvable : {}", name);
        }

        let mut stats: HashMap<u32, PlayerArmyStats> = HashMap::new();

        for record in &self.matches {
            if record.status != MatchStatus::Completed || !record.counts_for_elo {
                continue;
            }
            let Some(outcome) = record.outcome else {
                continue;
            };

            let (army_id, won, elo_delta) = if normalize_name(&record.player1) == key {
                (
                    record.player1_army_id,
                    match outcome {
                        MatchOutcome::Player1Win => Some(true),
                        MatchOutcome::Player2Win => Some(false),
                        MatchOutcome::Draw => None,
                    },
                    record.player1_new - record.player1_old,
                )
            } else if normalize_name(&record.player2) == key {
                (
                    record.player2_army_id,
                    match outcome {
                        MatchOutcome::Player2Win => Some(true),
                        MatchOutcome::Player1Win => Some(false),
                        MatchOutcome::Draw => None,
                    },
                    record.player2_new - record.player2_old,
                )
            } else {
                continue;
            };

            let Some(army_id) = army_id else {
                continue;
            };

            let entry = stats.entry(army_id).or_insert(PlayerArmyStats {
                army_id,
                wins: 0,
                draws: 0,
                losses: 0,
                elo_delta: 0.0,
            });
            match won {
                Some(true) => entry.wins += 1,
                Some(false) => entry.losses += 1,
                None => entry.draws += 1,
            }
            entry.elo_delta += elo_delta;
        }

        let mut ranking: Vec<PlayerArmyStats> = stats.into_values().collect();
        ranking.sort_by(|left, right| {
            right
                .win_rate()
                .partial_cmp(&left.win_rate())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.total().cmp(&left.total()))
                .then_with(|| left.army_id.cmp(&right.army_id))
        });
        Ok(ranking)
    }

    pub fn army_player_stats(&self, army_id: u32) -> Vec<ArmyPlayerStats> {
        let mut stats: HashMap<String, ArmyPlayerStats> = HashMap::new();

        for record in &self.matches {
            if record.status != MatchStatus::Completed || !record.counts_for_elo {
                continue;
            }
            let Some(outcome) = record.outcome else {
                continue;
            };

            if record.player1_army_id == Some(army_id) {
                let key = normalize_name(&record.player1);
                let entry = stats.entry(key).or_insert_with(|| ArmyPlayerStats {
                    player_name: record.player1.clone(),
                    wins: 0,
                    draws: 0,
                    losses: 0,
                });
                match outcome {
                    MatchOutcome::Player1Win => entry.wins += 1,
                    MatchOutcome::Player2Win => entry.losses += 1,
                    MatchOutcome::Draw => entry.draws += 1,
                }
            }

            if record.player2_army_id == Some(army_id) {
                let key = normalize_name(&record.player2);
                let entry = stats.entry(key).or_insert_with(|| ArmyPlayerStats {
                    player_name: record.player2.clone(),
                    wins: 0,
                    draws: 0,
                    losses: 0,
                });
                match outcome {
                    MatchOutcome::Player2Win => entry.wins += 1,
                    MatchOutcome::Player1Win => entry.losses += 1,
                    MatchOutcome::Draw => entry.draws += 1,
                }
            }
        }

        let mut ranking: Vec<ArmyPlayerStats> = stats.into_values().collect();
        ranking.sort_by(|left, right| {
            right
                .win_rate()
                .partial_cmp(&left.win_rate())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.total().cmp(&left.total()))
                .then_with(|| {
                    left.player_name
                        .to_lowercase()
                        .cmp(&right.player_name.to_lowercase())
                })
        });
        ranking
    }

    pub fn army_ranking(&self) -> Vec<ArmyMatchStats> {
        let mut stats: HashMap<u32, ArmyMatchStats> = HashMap::new();

        for record in &self.matches {
            if record.status != MatchStatus::Completed {
                continue;
            }
            if !record.counts_for_elo {
                continue;
            }
            let Some(outcome) = record.outcome else {
                continue;
            };
            if let Some(army_id) = record.player1_army_id {
                let entry = stats.entry(army_id).or_insert(ArmyMatchStats {
                    army_id,
                    wins: 0,
                    draws: 0,
                    losses: 0,
                });
                match outcome {
                    MatchOutcome::Player1Win => entry.wins += 1,
                    MatchOutcome::Player2Win => entry.losses += 1,
                    MatchOutcome::Draw => entry.draws += 1,
                }
            }

            if let Some(army_id) = record.player2_army_id {
                let entry = stats.entry(army_id).or_insert(ArmyMatchStats {
                    army_id,
                    wins: 0,
                    draws: 0,
                    losses: 0,
                });
                match outcome {
                    MatchOutcome::Player1Win => entry.losses += 1,
                    MatchOutcome::Player2Win => entry.wins += 1,
                    MatchOutcome::Draw => entry.draws += 1,
                }
            }
        }

        let mut ranking: Vec<ArmyMatchStats> = stats.into_values().collect();
        ranking.sort_by(|left, right| {
            right
                .win_rate()
                .partial_cmp(&left.win_rate())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.total().cmp(&left.total()))
                .then_with(|| left.army_id.cmp(&right.army_id))
        });
        ranking
    }

    pub fn army_stats(&self, army_id: u32) -> Option<ArmyMatchStats> {
        self.army_ranking()
            .into_iter()
            .find(|stats| stats.army_id == army_id)
    }

    pub fn army_matches(&self, army_id: u32, limit: usize) -> Vec<&MatchRecord> {
        self.matches
            .iter()
            .filter(|record| {
                record.player1_army_id == Some(army_id) || record.player2_army_id == Some(army_id)
            })
            .take(limit)
            .collect()
    }

    pub fn ranking(&self) -> Vec<&Player> {
        let mut players: Vec<&Player> = self.players.values().collect();
        players.sort_by(|a, b| {
            b.rating
                .partial_cmp(&a.rating)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.name.cmp(&b.name))
        });
        players
    }
}

fn outcome_to_str(outcome: MatchOutcome) -> &'static str {
    match outcome {
        MatchOutcome::Player1Win => "player1_win",
        MatchOutcome::Player2Win => "player2_win",
        MatchOutcome::Draw => "draw",
    }
}

fn outcome_option_to_str(outcome: Option<MatchOutcome>) -> String {
    outcome.map(outcome_to_str).unwrap_or("").to_string()
}

fn row_to_match(row: &rusqlite::Row<'_>) -> rusqlite::Result<MatchRecord> {
    let outcome_raw: Option<String> = row.get(3)?;
    let outcome = match outcome_raw.as_deref() {
        Some("player1_win") => Some(MatchOutcome::Player1Win),
        Some("player2_win") => Some(MatchOutcome::Player2Win),
        Some("draw") => Some(MatchOutcome::Draw),
        None | Some("") => None,
        Some(other) => {
            return Err(rusqlite::Error::InvalidColumnType(
                3,
                other.to_string(),
                rusqlite::types::Type::Text,
            ));
        }
    };

    let status_raw: Option<String> = row.get(20)?;
    let status = MatchStatus::parse(status_raw.as_deref().unwrap_or("completed"));

    Ok(MatchRecord {
        id: row.get(0)?,
        player1: row.get(1)?,
        player2: row.get(2)?,
        status,
        outcome,
        player1_old: row.get(4)?,
        player1_new: row.get(5)?,
        player2_old: row.get(6)?,
        player2_new: row.get(7)?,
        player1_objectives: row.get(8)?,
        player1_survivors: row.get(9)?,
        player2_objectives: row.get(10)?,
        player2_survivors: row.get(11)?,
        player1_army_id: row.get(12)?,
        player2_army_id: row.get(13)?,
        scenario_id: row.get(14)?,
        scenario_other: row.get(15)?,
        scenario_name: row.get(16)?,
        tournament_id: row.get(17)?,
        tournament_phase: row.get(18)?,
        tournament_name: row.get(19)?,
        tournament_pool_name: row.get(40)?,
        tournament_pool_id: None,
        player1_report: None,
        player2_report: None,
        player1_secondary_slugs: decode_slug_list(row.get(21)?),
        player2_secondary_slugs: decode_slug_list(row.get(22)?),
        player1_chosen_secondary: row.get(23)?,
        player2_chosen_secondary: row.get(24)?,
        lieutenant_winner: row.get(25)?,
        lieutenant_winner_choice: row.get(26)?,
        lieutenant_other_choice: row.get(27)?,
        partie_step: row.get(28)?,
        created_by: row.get(29)?,
        player1_army_list_code: row.get(30)?,
        player2_army_list_code: row.get(31)?,
        player1_army_list_id: row.get(32)?,
        player2_army_list_id: row.get(33)?,
        recorded_at: row.get(34)?,
        secondary_pool_slugs: decode_slug_list(row.get(35)?),
        counts_for_elo: row.get::<_, i64>(36)? != 0,
        scenario_url: row.get(37)?,
        adversaire: row.get(38)?,
        client_uuid: row.get(39)?,
    })
}

fn attach_match_reports(conn: &Connection, matches: &mut [MatchRecord]) -> Result<()> {
    let mut stmt = conn.prepare(
        "
        SELECT id, match_id, player_name, body_md, created_at, updated_at, status, published_at
        FROM match_reports
        ",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, u64>(4)?,
            row.get::<_, u64>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<u64>>(7)?,
        ))
    })?;

    for row in rows {
        let (id, match_id, player_name, body_md, created_at, updated_at, status, published_at) =
            row?;
        let Some(record) = matches.iter_mut().find(|record| record.id == match_id) else {
            continue;
        };
        let report = MatchReport {
            id,
            body_md,
            status: ReportStatus::parse(&status),
            published_at,
            created_at,
            updated_at,
        };
        if normalize_name(&record.player1) == normalize_name(&player_name) {
            record.player1_report = Some(report);
        } else if normalize_name(&record.player2) == normalize_name(&player_name) {
            record.player2_report = Some(report);
        }
    }

    Ok(())
}

fn insert_match_report(
    conn: &Connection,
    match_id: u64,
    player_name: &str,
    report: &MatchReport,
) -> Result<()> {
    conn.execute(
        "
        INSERT INTO match_reports (
            id, match_id, player_name, body_md, created_at, updated_at, status, published_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
        ",
        params![
            report.id,
            match_id,
            player_name,
            report.body_md,
            report.created_at,
            report.updated_at,
            report.status.as_str(),
            report.published_at,
        ],
    )?;
    Ok(())
}

fn push_recent_report(items: &mut Vec<RecentMatchReport>, record: &MatchRecord, player1: bool) {
    let report = if player1 {
        record.player1_report.as_ref()
    } else {
        record.player2_report.as_ref()
    };
    let Some(report) = report else {
        return;
    };
    if report.status != ReportStatus::Published {
        return;
    }
    let published_at = report.published_at.unwrap_or(report.created_at);
    let (author_name, opponent_name, author_army_id, opponent_army_id, author_slot) = if player1 {
        (
            record.player1.clone(),
            record.player2.clone(),
            record.player1_army_id,
            record.player2_army_id,
            "player1",
        )
    } else {
        (
            record.player2.clone(),
            record.player1.clone(),
            record.player2_army_id,
            record.player1_army_id,
            "player2",
        )
    };
    items.push(RecentMatchReport {
        match_id: record.id,
        report_id: report.id,
        author_name,
        author_slot,
        opponent_name,
        author_army_id,
        opponent_army_id,
        scenario_name: record.scenario_name.clone(),
        tournament_id: record.tournament_id,
        tournament_phase: record.tournament_phase.clone(),
        tournament_name: record.tournament_name.clone(),
        counts_for_elo: record.counts_for_elo,
        excerpt: report_excerpt(&report.body_md, 280),
        published_at,
        updated_at: report.updated_at,
    });
}

fn adjust_player_match_count(player: &mut Player, score: crate::elo::MatchScore, delta: i32) {
    match score {
        crate::elo::MatchScore::Win => {
            player.wins = (player.wins as i32 + delta).max(0) as u32;
        }
        crate::elo::MatchScore::Draw => {
            player.draws = (player.draws as i32 + delta).max(0) as u32;
        }
        crate::elo::MatchScore::Loss => {
            player.losses = (player.losses as i32 + delta).max(0) as u32;
        }
    }
}

pub fn normalize_name(name: &str) -> String {
    name.trim().to_lowercase()
}

#[derive(Debug, Clone)]
pub struct FixTournamentArmyReport {
    pub tournament_id: i64,
    pub player_name: String,
    pub army_id: u32,
    pub registration_updated: bool,
    pub tournament_matches_updated: u32,
    pub matches_updated: u32,
}

/// Corrige l'armée d'un joueur pour un tournoi (inscription + matchs tournoi + table matches).
///
/// Si `bracket_only` est vrai, ne touche pas à l'inscription ni aux matchs de poule
/// (uniquement `round_of_16` / `quarter` / `semi` / `final`).
pub fn fix_tournament_player_army(
    db_path: &Path,
    tournament_id: i64,
    player_name: &str,
    army_id: u32,
) -> Result<FixTournamentArmyReport> {
    fix_tournament_player_army_opts(db_path, tournament_id, player_name, army_id, false)
}

pub fn fix_tournament_player_army_opts(
    db_path: &Path,
    tournament_id: i64,
    player_name: &str,
    army_id: u32,
    bracket_only: bool,
) -> Result<FixTournamentArmyReport> {
    let player_name = player_name.trim();
    if player_name.is_empty() {
        bail!("indiquez un nom de joueur");
    }
    let key = normalize_name(player_name);

    let conn = Connection::open(db_path)
        .with_context(|| format!("impossible d'ouvrir {}", db_path.display()))?;
    migrate(&conn)?;

    let canonical_name: Option<String> = conn
        .query_row(
            "
            SELECT player_name FROM tournament_registrations
            WHERE tournament_id = ?1 AND player_name_key = ?2
            ",
            params![tournament_id, key],
            |row| row.get(0),
        )
        .ok();

    if canonical_name.is_none() {
        bail!("joueur « {player_name} » introuvable dans le tournoi {tournament_id}");
    }

    let name = canonical_name.as_deref().unwrap_or(player_name);

    let registration_updated = if bracket_only {
        false
    } else {
        conn.execute(
            "
            UPDATE tournament_registrations SET army_id = ?1
            WHERE tournament_id = ?2 AND player_name_key = ?3
            ",
            params![army_id, tournament_id, key],
        )? > 0
    };

    let tournament_matches_updated = {
        let phase_filter = if bracket_only {
            " AND phase != 'pool'"
        } else {
            ""
        };
        let p1 = conn.execute(
            &format!(
                "
            UPDATE tournament_matches SET player1_army_id = ?1
            WHERE tournament_id = ?2 AND lower(player1) = ?3{phase_filter}
            "
            ),
            params![army_id, tournament_id, key],
        )? as u32;
        let p2 = conn.execute(
            &format!(
                "
            UPDATE tournament_matches SET player2_army_id = ?1
            WHERE tournament_id = ?2 AND lower(player2) = ?3{phase_filter}
            "
            ),
            params![army_id, tournament_id, key],
        )? as u32;
        p1 + p2
    };

    let matches_updated = {
        let phase_filter = if bracket_only {
            " AND tournament_phase IS NOT NULL AND tournament_phase != 'pool'"
        } else {
            ""
        };
        let p1 = conn.execute(
            &format!(
                "
            UPDATE matches SET player1_army_id = ?1
            WHERE tournament_id = ?2 AND lower(player1) = ?3{phase_filter}
            "
            ),
            params![army_id, tournament_id, key],
        )? as u32;
        let p2 = conn.execute(
            &format!(
                "
            UPDATE matches SET player2_army_id = ?1
            WHERE tournament_id = ?2 AND lower(player2) = ?3{phase_filter}
            "
            ),
            params![army_id, tournament_id, key],
        )? as u32;
        p1 + p2
    };

    Ok(FixTournamentArmyReport {
        tournament_id,
        player_name: name.to_string(),
        army_id,
        registration_updated,
        tournament_matches_updated,
        matches_updated,
    })
}

#[derive(Debug, Clone)]
pub struct MergePlayersReport {
    pub keep_name: String,
    pub merged_aliases: Vec<String>,
    pub matches_rewritten: u32,
    pub rating: f64,
    pub wins: u32,
    pub draws: u32,
    pub losses: u32,
}

/// Fusionne des doublons de joueurs vers `keep_name`, conserve tous les matchs,
/// puis recalcule l'ELO chronologiquement.
pub fn merge_players(
    db_path: &Path,
    keep_name: &str,
    alias_names: &[&str],
    k_factor: f64,
) -> Result<MergePlayersReport> {
    let keep_name = keep_name.trim();
    if keep_name.is_empty() {
        bail!("indiquez le nom à conserver");
    }
    if alias_names.is_empty() {
        bail!("indiquez au moins un alias à fusionner");
    }

    let keep_key = normalize_name(keep_name);
    let mut alias_keys = Vec::new();
    for alias in alias_names {
        let key = normalize_name(alias);
        if key.is_empty() {
            bail!("alias vide");
        }
        if key == keep_key {
            bail!("un alias ne peut pas être identique au nom conservé");
        }
        if alias_keys.contains(&key) {
            continue;
        }
        alias_keys.push(key);
    }

    let conn = Connection::open(db_path)
        .with_context(|| format!("impossible d'ouvrir {}", db_path.display()))?;
    migrate(&conn)?;
    let tx = conn.unchecked_transaction()?;

    let mut players: HashMap<String, Player> = HashMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT name_key, name, rating, wins, draws, losses, discord_username FROM players",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                Player {
                    name: row.get(1)?,
                    rating: row.get(2)?,
                    wins: row.get(3)?,
                    draws: row.get(4)?,
                    losses: row.get(5)?,
                    discord_username: row.get(6)?,
                },
            ))
        })?;
        for row in rows {
            let (key, player) = row?;
            players.insert(key, player);
        }
    }

    for key in &alias_keys {
        if !players.contains_key(key) {
            bail!("joueur alias introuvable : {key}");
        }
    }

    let mut discord = players
        .get(&keep_key)
        .and_then(|p| p.discord_username.clone());
    if discord.is_none() {
        for key in &alias_keys {
            if let Some(value) = players.get(key).and_then(|p| p.discord_username.clone()) {
                discord = Some(value);
                break;
            }
        }
    }

    // Libérer le pseudo Discord des aliases avant de l'attribuer au joueur conservé
    // (contrainte UNIQUE sur players.discord_username).
    for key in &alias_keys {
        tx.execute(
            "UPDATE players SET discord_username = NULL WHERE name_key = ?1",
            params![key],
        )?;
    }

    if !players.contains_key(&keep_key) {
        tx.execute(
            "
            INSERT INTO players (name_key, name, rating, wins, draws, losses, discord_username)
            VALUES (?1, ?2, ?3, 0, 0, 0, ?4)
            ",
            params![keep_key, keep_name, crate::player::DEFAULT_RATING, discord,],
        )?;
    } else {
        tx.execute(
            "
            UPDATE players
            SET name = ?1, discord_username = COALESCE(?2, discord_username)
            WHERE name_key = ?3
            ",
            params![keep_name, discord, keep_key],
        )?;
    }

    let mut name_variants: HashMap<String, Vec<String>> = HashMap::new();
    let mut collect_name = |name: String| {
        let key = normalize_name(&name);
        name_variants.entry(key).or_default().push(name);
    };
    for player in players.values() {
        collect_name(player.name.clone());
    }
    {
        let mut stmt = tx.prepare(
            "
            SELECT DISTINCT player1 FROM matches
            UNION SELECT DISTINCT player2 FROM matches
            UNION SELECT DISTINCT player1 FROM tournament_matches WHERE player1 IS NOT NULL
            UNION SELECT DISTINCT player2 FROM tournament_matches WHERE player2 IS NOT NULL
            UNION SELECT DISTINCT forfeit_player FROM tournament_matches WHERE forfeit_player IS NOT NULL
            UNION SELECT DISTINCT player_name FROM tournament_registrations
            UNION SELECT DISTINCT player_name FROM tournament_players
            UNION SELECT DISTINCT player_name FROM pool_players
            ",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            collect_name(row?);
        }
    }

    let mut matches_rewritten = 0u32;
    for alias_key in &alias_keys {
        let variants = name_variants
            .get(alias_key)
            .cloned()
            .unwrap_or_else(|| vec![alias_key.clone()]);
        for variant in variants {
            matches_rewritten += tx.execute(
                "UPDATE matches SET player1 = ?1 WHERE player1 = ?2",
                params![keep_name, variant],
            )? as u32;
            matches_rewritten += tx.execute(
                "UPDATE matches SET player2 = ?1 WHERE player2 = ?2",
                params![keep_name, variant],
            )? as u32;
            tx.execute(
                "UPDATE tournament_matches SET player1 = ?1 WHERE player1 = ?2",
                params![keep_name, variant],
            )?;
            tx.execute(
                "UPDATE tournament_matches SET player2 = ?1 WHERE player2 = ?2",
                params![keep_name, variant],
            )?;
            tx.execute(
                "UPDATE tournament_matches SET forfeit_player = ?1 WHERE forfeit_player = ?2",
                params![keep_name, variant],
            )?;
        }

        rewrite_keyed_player_rows(
            &tx,
            "tournament_registrations",
            alias_key,
            keep_name,
            &keep_key,
        )?;
        rewrite_keyed_player_rows(&tx, "tournament_players", alias_key, keep_name, &keep_key)?;
        rewrite_keyed_player_rows(&tx, "pool_players", alias_key, keep_name, &keep_key)?;

        tx.execute(
            "DELETE FROM players WHERE name_key = ?1",
            params![alias_key],
        )?;
    }

    tx.commit()?;

    let stats = recompute_elo_from_matches(db_path, k_factor)?;
    let keep_stats = stats
        .get(&keep_key)
        .cloned()
        .with_context(|| format!("joueur fusionné introuvable après recalcul : {keep_name}"))?;

    Ok(MergePlayersReport {
        keep_name: keep_name.to_string(),
        merged_aliases: alias_names
            .iter()
            .map(|name| name.trim().to_string())
            .collect(),
        matches_rewritten,
        rating: keep_stats.rating,
        wins: keep_stats.wins,
        draws: keep_stats.draws,
        losses: keep_stats.losses,
    })
}

fn rewrite_keyed_player_rows(
    conn: &Connection,
    table: &str,
    alias_key: &str,
    keep_name: &str,
    keep_key: &str,
) -> Result<()> {
    let scope_column = match table {
        "tournament_registrations" | "tournament_players" => "tournament_id",
        "pool_players" => "pool_id",
        _ => bail!("table non supportée pour fusion : {table}"),
    };

    let sql = format!("SELECT DISTINCT {scope_column} FROM {table} WHERE player_name_key = ?1");
    let scopes: Vec<i64> = {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![alias_key], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    for scope_id in scopes {
        let keep_exists: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {table} WHERE {scope_column} = ?1 AND player_name_key = ?2)"
            ),
            params![scope_id, keep_key],
            |row| row.get(0),
        )?;

        if keep_exists {
            // Conflit : conserver la ligne la plus « active » pour les snapshots tournoi.
            if table == "tournament_players" {
                let alias_activity: (i64, i64, i64) = conn.query_row(
                    "
                    SELECT COALESCE(pool_points, 0), COALESCE(pool_objectives, 0),
                           COALESCE(pool_survivors, 0)
                    FROM tournament_players
                    WHERE tournament_id = ?1 AND player_name_key = ?2
                    ",
                    params![scope_id, alias_key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                let keep_activity: (i64, i64, i64) = conn.query_row(
                    "
                    SELECT COALESCE(pool_points, 0), COALESCE(pool_objectives, 0),
                           COALESCE(pool_survivors, 0)
                    FROM tournament_players
                    WHERE tournament_id = ?1 AND player_name_key = ?2
                    ",
                    params![scope_id, keep_key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                if alias_activity > keep_activity {
                    conn.execute(
                        "DELETE FROM tournament_players WHERE tournament_id = ?1 AND player_name_key = ?2",
                        params![scope_id, keep_key],
                    )?;
                    conn.execute(
                        "
                        UPDATE tournament_players
                        SET player_name = ?1, player_name_key = ?2
                        WHERE tournament_id = ?3 AND player_name_key = ?4
                        ",
                        params![keep_name, keep_key, scope_id, alias_key],
                    )?;
                } else {
                    conn.execute(
                        "DELETE FROM tournament_players WHERE tournament_id = ?1 AND player_name_key = ?2",
                        params![scope_id, alias_key],
                    )?;
                }
            } else if table == "pool_players" {
                // Deux entrées dans la même poule = doublon : supprimer l'alias.
                conn.execute(
                    "DELETE FROM pool_players WHERE pool_id = ?1 AND player_name_key = ?2",
                    params![scope_id, alias_key],
                )?;
            } else {
                // registrations : supprimer l'alias en double
                conn.execute(
                    "DELETE FROM tournament_registrations WHERE tournament_id = ?1 AND player_name_key = ?2",
                    params![scope_id, alias_key],
                )?;
            }
        } else {
            conn.execute(
                &format!(
                    "
                    UPDATE {table}
                    SET player_name = ?1, player_name_key = ?2
                    WHERE {scope_column} = ?3 AND player_name_key = ?4
                    "
                ),
                params![keep_name, keep_key, scope_id, alias_key],
            )?;
        }
    }

    Ok(())
}

/// Recalcule rating / W-D-L de tous les joueurs à partir des outcomes, chronologiquement.
pub fn recompute_elo_from_matches(
    db_path: &Path,
    k_factor: f64,
) -> Result<HashMap<String, Player>> {
    let conn = Connection::open(db_path)
        .with_context(|| format!("impossible d'ouvrir {}", db_path.display()))?;
    migrate(&conn)?;

    let mut players: HashMap<String, Player> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT name_key, name, discord_username FROM players")?;
        let rows = stmt.query_map([], |row| {
            let key: String = row.get(0)?;
            let mut player = Player::new(row.get::<_, String>(1)?);
            player.discord_username = row.get(2)?;
            Ok((key, player))
        })?;
        for row in rows {
            let (key, player) = row?;
            players.insert(key, player);
        }
    }

    let match_rows: Vec<(i64, String, String, Option<String>)> = {
        let mut stmt = conn.prepare(
            "
            SELECT id, player1, player2, outcome
            FROM matches
            WHERE outcome IS NOT NULL
              AND (status IS NULL OR status = 'completed')
              AND counts_for_elo = 1
            ORDER BY recorded_at ASC, id ASC
            ",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    let tx = conn.unchecked_transaction()?;
    for (match_id, player1, player2, outcome_raw) in match_rows {
        let Some(outcome_raw) = outcome_raw else {
            continue;
        };
        let outcome = match outcome_raw.as_str() {
            "player1_win" => MatchOutcome::Player1Win,
            "player2_win" => MatchOutcome::Player2Win,
            _ => MatchOutcome::Draw,
        };
        let key1 = normalize_name(&player1);
        let key2 = normalize_name(&player2);

        if !players.contains_key(&key1) {
            players.insert(key1.clone(), Player::new(player1.clone()));
        }
        if !players.contains_key(&key2) {
            players.insert(key2.clone(), Player::new(player2.clone()));
        }

        let old1 = players.get(&key1).unwrap().rating;
        let old2 = players.get(&key2).unwrap().rating;
        let score1 = outcome.score_for_player1();
        let (new1, new2) = crate::elo::update_ratings(old1, old2, score1, k_factor);
        let score2 = match score1 {
            crate::elo::MatchScore::Win => crate::elo::MatchScore::Loss,
            crate::elo::MatchScore::Draw => crate::elo::MatchScore::Draw,
            crate::elo::MatchScore::Loss => crate::elo::MatchScore::Win,
        };

        {
            let p1 = players.get_mut(&key1).unwrap();
            p1.name = player1.clone();
            p1.rating = new1;
            p1.record_match(score1);
        }
        {
            let p2 = players.get_mut(&key2).unwrap();
            p2.name = player2.clone();
            p2.rating = new2;
            p2.record_match(score2);
        }

        tx.execute(
            "
            UPDATE matches
            SET player1_old = ?1, player1_new = ?2,
                player2_old = ?3, player2_new = ?4
            WHERE id = ?5
            ",
            params![old1, new1, old2, new2, match_id],
        )?;
    }

    for (key, player) in &players {
        tx.execute(
            "
            INSERT INTO players (name_key, name, rating, wins, draws, losses, discord_username)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(name_key) DO UPDATE SET
                name = excluded.name,
                rating = excluded.rating,
                wins = excluded.wins,
                draws = excluded.draws,
                losses = excluded.losses,
                discord_username = COALESCE(players.discord_username, excluded.discord_username)
            ",
            params![
                key,
                player.name,
                player.rating,
                player.wins,
                player.draws,
                player.losses,
                player.discord_username,
            ],
        )?;
    }

    tx.commit()?;
    Ok(players)
}

fn max_match_id_in_db(conn: &Connection) -> Result<u64> {
    let max_id: i64 = conn
        .query_row("SELECT COALESCE(MAX(id), 0) FROM matches", [], |row| {
            row.get(0)
        })
        .unwrap_or(0);
    Ok(max_id.max(0) as u64)
}

fn has_tournament_match_rows(conn: &Connection) -> bool {
    conn.query_row(
        "
        SELECT 1 FROM sqlite_master
        WHERE type = 'table' AND name = 'tournament_match_rows'
        ",
        [],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

/// Supprime les `in_progress` rattachés à un tournoi mais plus liés à aucune
/// ligne `tournament_match_rows` (doublons créés avant les correctifs FK).
fn purge_orphan_tournament_in_progress(conn: &Connection) -> Result<()> {
    if !has_tournament_match_rows(conn) {
        return Ok(());
    }

    conn.execute(
        "
        DELETE FROM match_reports
        WHERE match_id IN (
            SELECT m.id
            FROM matches m
            WHERE COALESCE(m.status, '') = 'in_progress'
              AND m.tournament_id IS NOT NULL
              AND NOT EXISTS (
                  SELECT 1 FROM tournament_match_rows t
                  WHERE t.match_id = m.id
              )
        )
        ",
        [],
    )?;
    conn.execute(
        "
        DELETE FROM matches
        WHERE COALESCE(status, '') = 'in_progress'
          AND tournament_id IS NOT NULL
          AND NOT EXISTS (
              SELECT 1 FROM tournament_match_rows t
              WHERE t.match_id = matches.id
          )
        ",
        [],
    )?;
    Ok(())
}

/// Passe en `completed` les parties encore `in_progress` alors que le match de
/// tournoi lié a déjà un résultat (`submitted` / `confirmed`).
fn close_finished_tournament_in_progress(conn: &Connection) -> Result<()> {
    if !has_tournament_match_rows(conn) {
        return Ok(());
    }

    conn.execute(
        "
        UPDATE matches
        SET status = 'completed',
            partie_step = COALESCE(partie_step, 'resultat'),
            recorded_at = CASE
                WHEN recorded_at IS NULL OR recorded_at = 0
                    THEN CAST(strftime('%s', 'now') AS INTEGER)
                ELSE recorded_at
            END
        WHERE COALESCE(status, '') = 'in_progress'
          AND id IN (
              SELECT t.match_id
              FROM tournament_match_rows t
              WHERE t.match_id IS NOT NULL
                AND t.status IN ('submitted', 'confirmed')
          )
        ",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "poissonnerie-leaderboard-test-{}",
            std::process::id()
        ))
    }

    #[test]
    fn names_are_case_insensitive() {
        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        assert!(board.add_player("alice").is_err());
        assert!(board.get_player("ALICE").is_ok());
    }

    #[test]
    fn player_matches_returns_only_player_games() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board.add_player("Charlie").unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        board
            .record_match(
                "Bob",
                "Charlie",
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let alice_matches = board.player_matches("Alice", 10).unwrap();
        assert_eq!(alice_matches.len(), 1);
        assert_eq!(alice_matches[0].player1, "Alice");

        let bob_matches = board.player_matches("Bob", 10).unwrap();
        assert_eq!(bob_matches.len(), 2);
    }

    #[test]
    fn listed_matches_skip_unconfirmed_result_ids() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board.add_player("Charlie").unwrap();

        let first = board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let hidden = board
            .record_match(
                "Bob",
                "Charlie",
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let third = board
            .record_match(
                "Alice",
                "Charlie",
                MatchOutcome::Draw,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let hidden_ids = HashSet::from([hidden.id]);
        assert_eq!(board.match_count(), 3);
        assert_eq!(board.listed_match_count(&hidden_ids), 2);

        let page = board.recent_matches_page(10, 0, &hidden_ids);
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].id, third.id);
        assert_eq!(page[1].id, first.id);

        let alice = board
            .player_matches_excluding("Alice", 10, &hidden_ids)
            .unwrap();
        assert_eq!(alice.len(), 2);
        assert!(alice.iter().all(|record| record.id != hidden.id));
    }

    #[test]
    fn player_top_armies_returns_most_played_with_tiebreak_on_recency() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();

        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Draw,
                32.0,
                MatchScores::default(),
                Some(102),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();

        let top = board.player_top_armies("Alice", 3).unwrap();
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].army_id, 101);
        assert_eq!(top[0].matches, 2);
        assert_eq!(top[1].army_id, 102);
        assert_eq!(top[1].matches, 1);
        assert_eq!(board.player_army_match_count("Alice", 101), 2);
        assert_eq!(board.player_army_match_count("Alice", 102), 1);
        assert_eq!(board.player_army_match_count("Alice", 999), 0);
    }

    #[test]
    fn player_army_stats_aggregates_outcomes_and_elo_from_player_perspective() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();

        let first = board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        let second = board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        let third = board
            .record_match(
                "Bob",
                "Alice",
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
                Some(201),
                Some(102),
                None,
                None,
                None,
            )
            .unwrap();
        let _friendly = board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        board.matches[0].counts_for_elo = false;

        let stats = board.player_army_stats("Alice").unwrap();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].army_id, 102);
        assert_eq!(stats[0].wins, 1);
        assert_eq!(stats[0].draws, 0);
        assert_eq!(stats[0].losses, 0);
        assert_eq!(stats[0].total(), 1);
        let expected_102 = third.player2_new - third.player2_old;
        assert!((stats[0].elo_delta - expected_102).abs() < 1e-9);

        assert_eq!(stats[1].army_id, 101);
        assert_eq!(stats[1].wins, 1);
        assert_eq!(stats[1].draws, 0);
        assert_eq!(stats[1].losses, 1);
        assert_eq!(stats[1].total(), 2);
        let expected_101 =
            (first.player1_new - first.player1_old) + (second.player1_new - second.player1_old);
        assert!((stats[1].elo_delta - expected_101).abs() < 1e-9);
    }

    #[test]
    fn army_player_stats_aggregates_per_player_including_mirrors() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();

        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(101),
                None,
                None,
                None,
            )
            .unwrap();

        let stats = board.army_player_stats(101);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].player_name, "Alice");
        assert_eq!(stats[0].wins, 2);
        assert_eq!(stats[0].losses, 1);
        assert_eq!(stats[0].total(), 3);
        assert_eq!(stats[1].player_name, "Bob");
        assert_eq!(stats[1].wins, 0);
        assert_eq!(stats[1].losses, 1);
        assert_eq!(stats[1].total(), 1);
    }

    #[test]
    fn army_ranking_aggregates_outcomes_per_army() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();

        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Draw,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(202),
                None,
                None,
                None,
            )
            .unwrap();

        let ranking = board.army_ranking();
        let army101 = ranking.iter().find(|entry| entry.army_id == 101).unwrap();
        assert_eq!(army101.wins, 1);
        assert_eq!(army101.draws, 1);
        assert_eq!(army101.losses, 1);
        assert!((army101.win_rate() - 50.0).abs() < 0.001);

        let army201 = ranking.iter().find(|entry| entry.army_id == 201).unwrap();
        assert_eq!(army201.wins, 0);
        assert_eq!(army201.draws, 1);
        assert_eq!(army201.losses, 1);
    }

    #[test]
    fn army_ranking_ignores_friendly_matches() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();

        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();

        let friendly = board
            .start_match(
                "Alice",
                "Bob",
                101,
                201,
                "Alice",
                Vec::new(),
                Vec::new(),
                false,
            )
            .unwrap();
        board
            .complete_match(
                friendly.id,
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
            )
            .unwrap();

        let ranking = board.army_ranking();
        let army101 = ranking.iter().find(|entry| entry.army_id == 101).unwrap();
        assert_eq!(army101.wins, 1);
        assert_eq!(army101.draws, 0);
        assert_eq!(army101.losses, 0);
        let army201 = ranking.iter().find(|entry| entry.army_id == 201).unwrap();
        assert_eq!(army201.wins, 0);
        assert_eq!(army201.losses, 1);
    }

    #[test]
    fn army_matches_returns_only_games_with_army() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();

        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                Some(101),
                Some(201),
                None,
                None,
                None,
            )
            .unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player2Win,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let matches = board.army_matches(101, 10);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].player1_army_id, Some(101));
    }

    #[test]
    fn sqlite_roundtrip() {
        let path = temp_db_path();
        let _ = fs::remove_file(&path);

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        board.save(&path).unwrap();

        let loaded = Leaderboard::load(&path).unwrap();
        assert_eq!(loaded.players.len(), 2);
        assert_eq!(loaded.matches.len(), 1);
        assert_eq!(loaded.get_player("Alice").unwrap().wins, 1);
        assert_eq!(loaded.get_player("Bob").unwrap().losses, 1);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn match_report_draft_stays_out_of_recent_feed() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        let recorded = board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        board
            .update_match_report(recorded.id, "Alice", "brouillon", ReportStatus::Draft)
            .unwrap();
        assert!(board.recent_published_reports(10, 0).0.is_empty());

        board
            .update_match_report(
                recorded.id,
                "Alice",
                "version publique",
                ReportStatus::Published,
            )
            .unwrap();
        let (recent, total) = board.recent_published_reports(10, 0);
        assert_eq!(total, 1);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].author_name, "Alice");
        assert_eq!(recent[0].excerpt, "version publique");
        assert!(recent[0].counts_for_elo);
        assert!(recent[0].tournament_id.is_none());

        board
            .update_match_report(
                recorded.id,
                "Alice",
                "version publique",
                ReportStatus::Draft,
            )
            .unwrap();
        assert!(board.recent_published_reports(10, 0).0.is_empty());

        let path = std::env::temp_dir().join(format!(
            "poissonnerie-report-status-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_file(&path);
        board.save(&path).unwrap();
        let loaded = Leaderboard::load(&path).unwrap();
        let report = loaded
            .get_match(recorded.id)
            .unwrap()
            .player1_report
            .as_ref()
            .unwrap();
        assert_eq!(report.status, ReportStatus::Draft);
        assert_eq!(report.body_md, "version publique");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn correct_match_updates_scores_and_reverses_elo() {
        use crate::player::MatchOutcome;

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();

        let started = board
            .start_match(
                "Alice",
                "Bob",
                101,
                201,
                "Alice",
                Vec::new(),
                Vec::new(),
                true,
            )
            .unwrap();
        let completed = board
            .complete_match(
                started.id,
                MatchOutcome::Player1Win,
                32.0,
                MatchScores {
                    player1_objectives: 8,
                    player1_survivors: 100,
                    player2_objectives: 5,
                    player2_survivors: 80,
                },
            )
            .unwrap();

        let alice_after_win = board.get_player("Alice").unwrap().rating;
        let bob_after_loss = board.get_player("Bob").unwrap().rating;
        assert_eq!(board.get_player("Alice").unwrap().wins, 1);
        assert_eq!(board.get_player("Bob").unwrap().losses, 1);

        let corrected = board
            .correct_match(
                completed.id,
                MatchOutcome::Player2Win,
                32.0,
                MatchScores {
                    player1_objectives: 3,
                    player1_survivors: 50,
                    player2_objectives: 7,
                    player2_survivors: 120,
                },
            )
            .unwrap();

        assert_eq!(corrected.player1_objectives, 3);
        assert_eq!(corrected.player2_objectives, 7);
        assert_eq!(corrected.outcome, Some(MatchOutcome::Player2Win));
        assert_eq!(board.get_player("Alice").unwrap().wins, 0);
        assert_eq!(board.get_player("Alice").unwrap().losses, 1);
        assert_eq!(board.get_player("Bob").unwrap().wins, 1);
        assert_eq!(board.get_player("Bob").unwrap().losses, 0);
        assert!(board.get_player("Alice").unwrap().rating < alice_after_win);
        assert!(board.get_player("Bob").unwrap().rating > bob_after_loss);
    }

    #[test]
    fn link_player_assigns_and_transfers_discord_username() {
        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();

        board
            .link_player_to_discord_username("Alice", Some("alice"))
            .unwrap();
        assert_eq!(
            board
                .get_player("Alice")
                .unwrap()
                .discord_username
                .as_deref(),
            Some("alice")
        );

        board
            .link_player_to_discord_username("Bob", Some("alice"))
            .unwrap();
        assert_eq!(board.get_player("Alice").unwrap().discord_username, None);
        assert_eq!(
            board.get_player("Bob").unwrap().discord_username.as_deref(),
            Some("alice")
        );

        board.link_player_to_discord_username("Bob", None).unwrap();
        assert_eq!(board.get_player("Bob").unwrap().discord_username, None);

        let error = board
            .link_player_to_discord_username("Inconnu", Some("alice"))
            .unwrap_err();
        assert!(error.to_string().contains("joueur introuvable"));
    }

    #[test]
    fn delete_unused_player_rejects_profiles_with_matches() {
        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board
            .record_match(
                "Alice",
                "Bob",
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let error = board.delete_unused_player("Alice").unwrap_err();
        assert!(error.to_string().contains("des parties sont encore"));
        assert!(board.get_player("Alice").is_ok());

        board.add_player("Charlie").unwrap();
        let removed = board.delete_unused_player("Charlie").unwrap();
        assert_eq!(removed.name, "Charlie");
        assert!(board.get_player("Charlie").is_err());
    }

    #[test]
    fn start_match_accepts_guest_adversaire() {
        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        let record = board
            .start_match_with_adversaire(
                "Alice",
                "Visiteur",
                101,
                201,
                "Alice",
                Vec::new(),
                Vec::new(),
                false,
                Some("Visiteur"),
            )
            .unwrap();
        assert!(record.is_guest_opponent());
        assert_eq!(record.player2, "Visiteur");
        assert_eq!(record.adversaire.as_deref(), Some("Visiteur"));
        assert!(!record.counts_for_elo);

        board
            .complete_match(
                record.id,
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
            )
            .unwrap();
        assert_eq!(board.get_player("Alice").unwrap().wins, 0);

        let ranked_error = board
            .start_match_with_adversaire(
                "Alice",
                "Visiteur",
                101,
                201,
                "Alice",
                Vec::new(),
                Vec::new(),
                true,
                Some("Visiteur"),
            )
            .unwrap_err();
        assert!(ranked_error.to_string().contains("adversaire inscrit"));
    }

    #[test]
    fn offline_sync_applies_elo_only_on_complete_and_rejects_duplicate_uuid() {
        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        let rating_before = board.get_player("Alice").unwrap().rating;
        let uuid = "11111111-1111-4111-8111-111111111111".to_string();

        let started = board
            .start_match_with_tournament(
                "Alice",
                "Bob",
                101,
                201,
                "Alice",
                Vec::new(),
                Vec::new(),
                true,
                None,
                None,
                None,
                None,
                None,
                Some(uuid.clone()),
            )
            .unwrap();
        assert_eq!(started.status, MatchStatus::InProgress);
        assert_eq!(started.client_uuid.as_deref(), Some(uuid.as_str()));
        assert_eq!(board.get_player("Alice").unwrap().rating, rating_before);

        board
            .apply_offline_partie_snapshot(
                started.id,
                InProgressMatchUpdate {
                    partie_step: Some("resultat".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(board.get_player("Alice").unwrap().rating, rating_before);

        let completed = board
            .complete_match(
                started.id,
                MatchOutcome::Player1Win,
                32.0,
                MatchScores::default(),
            )
            .unwrap();
        assert_eq!(completed.status, MatchStatus::Completed);
        let rating_after = board.get_player("Alice").unwrap().rating;
        assert!(rating_after > rating_before);

        let duplicate = board
            .start_match_with_tournament(
                "Alice",
                "Bob",
                101,
                201,
                "Alice",
                Vec::new(),
                Vec::new(),
                true,
                None,
                None,
                None,
                None,
                None,
                Some(uuid),
            )
            .unwrap_err();
        assert!(duplicate.to_string().contains("existe déjà"));
        assert_eq!(board.get_player("Alice").unwrap().rating, rating_after);
        assert_eq!(
            board
                .get_match_by_client_uuid("11111111-1111-4111-8111-111111111111")
                .map(|record| record.id),
            Some(completed.id)
        );
    }

    #[test]
    fn offline_snapshot_rejects_tournament_matches() {
        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        let record = board
            .start_match_with_tournament(
                "Alice",
                "Bob",
                101,
                201,
                "Alice",
                Vec::new(),
                Vec::new(),
                false,
                Some(1),
                Some("pool".into()),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let error = board
            .apply_offline_partie_snapshot(record.id, InProgressMatchUpdate::default())
            .unwrap_err();
        assert!(error.to_string().contains("uniquement en ligne"));
    }

    #[test]
    fn save_keeps_tournament_in_progress_link_across_progress_updates() {
        use crate::tournament_store::{CreateTournamentRequest, TournamentStore};

        let path = std::env::temp_dir().join(format!(
            "poissonnerie-save-fk-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_file(&path);

        let mut board = Leaderboard::default();
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board.save(&path).unwrap();

        let tournaments = TournamentStore::open(&path).unwrap();
        let tournament = tournaments
            .create(&CreateTournamentRequest {
                name: "Save FK".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "
                INSERT INTO tournament_matches (
                    tournament_id, phase, status, player1, player2
                ) VALUES (?1, 'pool', 'scheduled', 'Alice', 'Bob')
                ",
                params![tournament.id],
            )
            .unwrap();
        }
        let tm_id = {
            let conn = Connection::open(&path).unwrap();
            conn.query_row(
                "SELECT id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let placeholder = tournaments.linked_match_row(tm_id).unwrap().unwrap();
        assert_eq!(placeholder.1, "to_be_played");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE matches SET scenario_id = 42 WHERE id = ?1",
                params![placeholder.0 as i64],
            )
            .unwrap();
        }

        tournaments
            .promote_to_be_played_match(
                placeholder.0,
                101,
                201,
                "Alice",
                Some("pool"),
                None,
                None,
            )
            .unwrap();

        board = Leaderboard::load(&path).unwrap();
        let started = board.get_match(placeholder.0).unwrap();
        assert_eq!(
            started.partie_step.as_deref(),
            Some("secondaires"),
            "un match de coupe avec scénario s'ouvre sur les secondaires"
        );

        for step in ["scenario", "secondaires", "choix", "lieutenant", "resultat"] {
            board
                .update_in_progress_match(
                    placeholder.0,
                    InProgressMatchUpdate {
                        partie_step: Some(step.into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            board
                .save(&path)
                .unwrap_or_else(|error| panic!("save échoue à l'étape {step}: {error}"));
            let linked = tournaments.linked_match_row(tm_id).unwrap().unwrap();
            assert_eq!(linked.0, placeholder.0);
            assert_eq!(linked.1, "in_progress");
        }

        let _ = fs::remove_file(path);
    }

    #[test]
    fn allocate_match_id_skips_to_be_played_placeholders() {
        use crate::tournament_store::{CreateTournamentRequest, TournamentStore};

        let path = std::env::temp_dir().join(format!(
            "poissonnerie-next-id-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_file(&path);

        let mut board = Leaderboard::default();
        board.bind_db_path(&path);
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board.save(&path).unwrap();

        let tournaments = TournamentStore::open(&path).unwrap();
        let tournament = tournaments
            .create(&CreateTournamentRequest {
                name: "Next id".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "
                INSERT INTO tournament_matches (
                    tournament_id, phase, status, player1, player2
                ) VALUES (?1, 'pool', 'scheduled', 'Alice', 'Bob')
                ",
                params![tournament.id],
            )
            .unwrap();
        }
        let placeholder_id = {
            let conn = Connection::open(&path).unwrap();
            conn.query_row(
                "SELECT match_id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap() as u64
        };
        assert!(placeholder_id > 0);

        board = Leaderboard::load(&path).unwrap();
        assert!(board.get_match(placeholder_id).is_none());

        let started = board
            .start_match("Alice", "Bob", 101, 201, "Alice", Vec::new(), Vec::new(), false)
            .unwrap();
        assert!(
            started.id > placeholder_id,
            "next_id={} doit dépasser le placeholder {}",
            started.id,
            placeholder_id
        );
        board.save(&path).unwrap();

        let _ = fs::remove_file(path);
    }

    #[test]
    fn load_closes_in_progress_when_tournament_result_already_submitted() {
        use crate::tournament_store::{CreateTournamentRequest, TournamentStore};

        let path = std::env::temp_dir().join(format!(
            "poissonnerie-close-finished-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_file(&path);

        let mut board = Leaderboard::default();
        board.bind_db_path(&path);
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board.save(&path).unwrap();

        let tournaments = TournamentStore::open(&path).unwrap();
        let tournament = tournaments
            .create(&CreateTournamentRequest {
                name: "Close finished".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "
                INSERT INTO tournament_matches (
                    tournament_id, phase, status, player1, player2
                ) VALUES (?1, 'pool', 'scheduled', 'Alice', 'Bob')
                ",
                params![tournament.id],
            )
            .unwrap();
        }
        let tm_id = {
            let conn = Connection::open(&path).unwrap();
            conn.query_row(
                "SELECT id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let placeholder = tournaments.linked_match_row(tm_id).unwrap().unwrap();
        tournaments
            .promote_to_be_played_match(
                placeholder.0,
                101,
                201,
                "Alice",
                Some("pool"),
                None,
                None,
            )
            .unwrap();

        {
            let conn = Connection::open(&path).unwrap();
            // Simule un résultat tournoi déjà saisi alors que la partie reste in_progress.
            conn.execute(
                "
                UPDATE tournament_match_rows
                SET status = 'submitted', submitted_at = 1
                WHERE id = ?1
                ",
                params![tm_id],
            )
            .unwrap();
            conn.execute(
                "
                UPDATE matches
                SET status = 'in_progress',
                    outcome = 'player1_win',
                    player1_objectives = 3,
                    player2_objectives = 1
                WHERE id = ?1
                ",
                params![placeholder.0 as i64],
            )
            .unwrap();
        }

        board = Leaderboard::load(&path).unwrap();
        let record = board.get_match(placeholder.0).expect("partie liée");
        assert_eq!(record.status, MatchStatus::Completed);
        assert!(board.in_progress_matches().is_empty());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn save_replaces_colliding_to_be_played_placeholder() {
        use crate::tournament_store::{CreateTournamentRequest, TournamentStore};

        let path = std::env::temp_dir().join(format!(
            "poissonnerie-unique-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_file(&path);

        let mut board = Leaderboard::default();
        board.bind_db_path(&path);
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board.save(&path).unwrap();

        let tournaments = TournamentStore::open(&path).unwrap();
        let tournament = tournaments
            .create(&CreateTournamentRequest {
                name: "Unique".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "
                INSERT INTO tournament_matches (
                    tournament_id, phase, status, player1, player2
                ) VALUES (?1, 'pool', 'scheduled', 'Alice', 'Bob')
                ",
                params![tournament.id],
            )
            .unwrap();
        }
        let placeholder_id = {
            let conn = Connection::open(&path).unwrap();
            conn.query_row(
                "SELECT match_id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap() as u64
        };

        // Simule l'ancien bug : une partie en mémoire réutilise l'id du placeholder.
        board = Leaderboard::load(&path).unwrap();
        let started = board
            .start_match("Alice", "Bob", 101, 201, "Alice", Vec::new(), Vec::new(), false)
            .unwrap();
        // Force collision explicite.
        if let Some(record) = board.matches.iter_mut().find(|m| m.id == started.id) {
            record.id = placeholder_id;
        }
        board.highest_match_id = board.highest_match_id.max(placeholder_id);

        board
            .save(&path)
            .unwrap_or_else(|error| panic!("save ne doit plus échouer en UNIQUE: {error}"));

        let status: String = {
            let conn = Connection::open(&path).unwrap();
            conn.query_row(
                "SELECT status FROM matches WHERE id = ?1",
                params![placeholder_id as i64],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(status, "in_progress");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn load_purges_orphan_tournament_in_progress() {
        use crate::tournament_store::{CreateTournamentRequest, TournamentStore};

        let path = std::env::temp_dir().join(format!(
            "poissonnerie-orphans-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_file(&path);

        let mut board = Leaderboard::default();
        board.bind_db_path(&path);
        board.add_player("Alice").unwrap();
        board.add_player("Bob").unwrap();
        board.save(&path).unwrap();

        let tournaments = TournamentStore::open(&path).unwrap();
        let tournament = tournaments
            .create(&CreateTournamentRequest {
                name: "Orphans".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "
                INSERT INTO tournament_matches (
                    tournament_id, phase, status, player1, player2
                ) VALUES (?1, 'pool', 'scheduled', 'Alice', 'Bob')
                ",
                params![tournament.id],
            )
            .unwrap();
        }
        let tm_id = {
            let conn = Connection::open(&path).unwrap();
            conn.query_row(
                "SELECT id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let placeholder = tournaments.linked_match_row(tm_id).unwrap().unwrap();
        tournaments
            .promote_to_be_played_match(
                placeholder.0,
                101,
                201,
                "Alice",
                Some("pool"),
                None,
                None,
            )
            .unwrap();

        let orphan_id = {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "
                INSERT INTO matches (
                    player1, player2, outcome,
                    player1_old, player1_new, player2_old, player2_new,
                    tournament_id, tournament_phase, status, counts_for_elo, recorded_at
                ) VALUES (
                    'Alice', 'Bob', '',
                    0, 0, 0, 0,
                    ?1, 'pool', 'in_progress', 0, 0
                )
                ",
                params![tournament.id],
            )
            .unwrap();
            conn.last_insert_rowid() as u64
        };

        board = Leaderboard::load(&path).unwrap();
        assert!(
            board.get_match(orphan_id).is_none(),
            "l'orphelin in_progress doit être purgé au load"
        );
        assert!(
            board.get_match(placeholder.0).is_some(),
            "la partie liée au tournoi doit rester"
        );
        assert_eq!(board.in_progress_matches().len(), 1);

        let _ = fs::remove_file(path);
    }
}
