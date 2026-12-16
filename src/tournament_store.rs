use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use crate::army_list::require_lists;
use crate::army_list_store::get_or_create_in_conn;
use crate::match_record::now_unix;
use crate::migrate::{migrate, row_opt_text, row_text};
use crate::player::MatchOutcome;
use crate::store::normalize_name;
use crate::tournament::{
    army_visible_player_keys, bracket_format_for_pools, bracket_match_winner,
    bracket_scenario_phases, compute_bracket_placements, compute_display_status,
    compute_elo_deltas, compute_top_four, draw_seeded_pools, enrich_top_four_armies,
    expected_pool_scenario_count, placement_label, pool_round_robin_pairs, pool_scenario_letter,
    pool_scenario_slot_letters, registration_counts, round_of_16_barrage_pairings,
    sort_pool_standings, suggested_pool_count, tournament_capacity, tournament_points_for_player,
    BracketFormat, PlayerTournamentResult, Pool, PoolPlayer, RegistrationStatus, Tournament,
    TournamentDetail, TournamentListEntry, TournamentMatch, TournamentMatchStatus, TournamentPhase,
    TournamentPlayerSnapshot, TournamentRegistration, TournamentRegistrationPreview,
    TournamentScenarioSlot, TournamentStatus, TournamentStructure, DEFAULT_POOLS_DURATION_SECS,
    DEFAULT_QUALIFIED_PER_POOL, DEFAULT_SWISS_ROUNDS, MAX_POOL_SIZE, MAX_SWISS_ROUNDS,
};

const TOURNAMENT_SELECT: &str = "
    SELECT id, name, description, status, pool_count, bracket_format,
           created_at, started_at, pools_finalized_at, completed_at,
           list_validator_user_id, structure, swiss_rounds, qualified_per_pool,
           pools_end_at
    FROM tournaments
";

const REGISTRATION_SELECT: &str = "
    SELECT id, tournament_id, player_name, user_id, status,
           waitlist_position, requested_at, reviewed_at, reviewed_by, army_id,
           army_list_1, army_list_2, bracket_list_1, bracket_list_2,
           army_list_1_id, army_list_2_id, bracket_list_1_id, bracket_list_2_id,
           army_list_1_validated, army_list_2_validated
    FROM tournament_registrations
";

pub struct TournamentStore {
    conn: Mutex<Connection>,
}

#[derive(Debug, Deserialize)]
pub struct CreateTournamentRequest {
    pub name: String,
    #[serde(default = "default_bracket_format")]
    pub bracket_format: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateTournamentDetailsRequest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Date prévue de fin de la phase de poules (Unix). Absent = ne pas modifier.
    #[serde(default)]
    pub pools_end_at: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateTournamentFormatRequest {
    pub structure: String,
    #[serde(default)]
    pub swiss_rounds: Option<u8>,
    #[serde(default)]
    pub pool_count: Option<u8>,
    #[serde(default)]
    pub qualified_per_pool: Option<u8>,
}

fn default_bracket_format() -> String {
    "round_of_16".into()
}

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    // Inscription initiale sans listes (étape 1).
}

#[derive(Debug, Deserialize)]
pub struct CompleteRegistrationListsRequest {
    pub army_list_1: String,
    #[serde(default)]
    pub army_list_2: String,
}

#[derive(Debug, Deserialize)]
pub struct AdminRegisterRequest {
    pub player_name: String,
    /// Optionnel : déduit des codes de listes si absent.
    #[serde(default)]
    pub army_id: Option<u32>,
    pub army_list_1: String,
    #[serde(default)]
    pub army_list_2: String,
    /// Requis si le tournoi est déjà démarré (ajout en poule).
    #[serde(default)]
    pub pool_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateBracketListsRequest {
    pub bracket_list_1: String,
    #[serde(default)]
    pub bracket_list_2: String,
}

#[derive(Debug, Deserialize)]
pub struct SetPoolScenariosRequest {
    /// Exactement 5 IDs de scénarios (A–E).
    pub scenario_ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
pub struct RerollScenarioRequest {
    /// Lettre A–E (poules) ou index 0–3 (bracket_pool).
    pub slot: String,
}

#[derive(Debug, Deserialize)]
pub struct SetBracketScenarioPoolRequest {
    /// Exactement 4 IDs (non encore assignés aux tours).
    pub scenario_ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
pub struct SetFinalPoolScenariosRequest {
    /// IDs de scénarios A–E selon l'effectif de la poule finale.
    pub scenario_ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
pub struct SetupPoolsRequest {
    pub pools: Vec<PoolSetup>,
}

#[derive(Debug, Deserialize)]
pub struct PoolSetup {
    pub name: String,
    pub position: u8,
    pub players: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct SetupBracketRequest {
    pub matches: Vec<BracketSlotSetup>,
}

#[derive(Debug, Deserialize)]
pub struct BracketSlotSetup {
    pub bracket_slot: u32,
    pub player1: String,
    pub player2: String,
    #[serde(default)]
    pub quarter_player1: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SubmitMatchRequest {
    pub player1_objectives: u8,
    pub player2_objectives: u8,
    #[serde(default)]
    pub player1_survivors: u16,
    #[serde(default)]
    pub player2_survivors: u16,
    #[serde(default)]
    pub player1_army_id: Option<u32>,
    #[serde(default)]
    pub player2_army_id: Option<u32>,
    /// Slot 1 ou 2 parmi les listes d'inscription (poules) ou d'arbre.
    #[serde(default)]
    pub player1_list_slot: Option<u8>,
    #[serde(default)]
    pub player2_list_slot: Option<u8>,
    #[serde(default)]
    pub scenario_id: Option<i64>,
    #[serde(default)]
    pub scenario_other: Option<String>,
}

/// Joueur (ou admin) qui corrige un résultat pas encore confirmé.
#[derive(Debug, Clone)]
pub struct MatchActor {
    pub user_id: i64,
    pub is_admin: bool,
    pub player_name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PendingMatchConfirmation {
    pub match_id: i64,
    pub tournament_id: i64,
    pub tournament_name: String,
    pub opponent_name: String,
}

#[derive(Debug, Deserialize)]
pub struct ForfeitRequest {
    pub forfeit_player: String,
}

fn registration_list_pair(
    registration: &TournamentRegistration,
    use_final_lists: bool,
) -> (Option<&str>, Option<&str>) {
    if use_final_lists {
        (
            registration.bracket_list_1.as_deref(),
            registration.bracket_list_2.as_deref(),
        )
    } else {
        (
            registration.army_list_1.as_deref(),
            registration.army_list_2.as_deref(),
        )
    }
}

fn registration_list_for_slot(
    registration: &TournamentRegistration,
    use_final_lists: bool,
    slot: u8,
) -> Result<String> {
    let (list1, list2) = registration_list_pair(registration, use_final_lists);
    let code = match slot {
        1 => list1.filter(|s| !s.is_empty()),
        2 => list2.filter(|s| !s.is_empty()),
        _ => None,
    }
    .context(if use_final_lists {
        "choisissez la liste 1 ou 2 d'arbre"
    } else {
        "choisissez la liste 1 ou 2 d'inscription"
    })?;
    Ok(code.to_string())
}

fn infer_registration_list_slot(
    registration: &TournamentRegistration,
    use_final_lists: bool,
    code: Option<&str>,
) -> Option<u8> {
    let code = code?.trim();
    if code.is_empty() {
        return None;
    }
    let (list1, list2) = registration_list_pair(registration, use_final_lists);
    if list1.is_some_and(|c| c.trim() == code) {
        return Some(1);
    }
    if list2.is_some_and(|c| c.trim() == code) {
        return Some(2);
    }
    None
}

fn require_final_phase_lists(
    reg1: &TournamentRegistration,
    reg2: &TournamentRegistration,
) -> Result<()> {
    if !registration_has_bracket_lists(reg1) {
        bail!("le joueur 1 doit saisir sa liste d'arbre avant de jouer");
    }
    if !registration_has_bracket_lists(reg2) {
        bail!("le joueur 2 doit saisir sa liste d'arbre avant de jouer");
    }
    Ok(())
}

fn registration_has_bracket_lists(registration: &TournamentRegistration) -> bool {
    registration
        .bracket_list_1
        .as_ref()
        .is_some_and(|s| !s.trim().is_empty())
}

impl TournamentStore {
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

    pub fn referenced_player_keys(&self) -> Result<HashSet<String>> {
        let conn = self.conn.lock().unwrap();
        let mut keys = HashSet::new();

        for sql in [
            "SELECT player_name_key FROM tournament_registrations",
            "SELECT player_name_key FROM tournament_players",
            "SELECT player_name_key FROM pool_players",
        ] {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                let key = row?;
                if !key.is_empty() {
                    keys.insert(key);
                }
            }
        }

        {
            let mut stmt = conn.prepare(
                "
                SELECT player1 FROM tournament_matches WHERE player1 IS NOT NULL
                UNION SELECT player2 FROM tournament_matches WHERE player2 IS NOT NULL
                UNION SELECT forfeit_player FROM tournament_matches WHERE forfeit_player IS NOT NULL
                ",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                let key = normalize_name(&row?);
                if !key.is_empty() {
                    keys.insert(key);
                }
            }
        }

        Ok(keys)
    }

    pub fn list(&self) -> Result<Vec<Tournament>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!("{TOURNAMENT_SELECT} ORDER BY id DESC"))?;
        let rows = stmt.query_map([], row_to_tournament)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_entries(&self) -> Result<Vec<TournamentListEntry>> {
        let conn = self.conn.lock().unwrap();
        let tournaments = {
            let mut stmt = conn.prepare(&format!("{TOURNAMENT_SELECT} ORDER BY id DESC"))?;
            let rows = stmt.query_map([], row_to_tournament)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        tournaments
            .into_iter()
            .map(|tournament| {
                let registrations = self.list_registrations_in_conn(&conn, tournament.id)?;
                let matches = self.list_matches_in_conn(&conn, tournament.id)?;
                let (registered_count, waitlist_count) = registration_counts(&registrations);
                let display_status = compute_display_status(&tournament, &matches);
                let mut top_four = if tournament.status == TournamentStatus::Completed {
                    compute_top_four(&matches)
                } else {
                    Vec::new()
                };
                enrich_top_four_armies(&mut top_four, &registrations);
                let bracket_matches: Vec<_> = matches
                    .iter()
                    .filter(|m| m.phase != TournamentPhase::Pool)
                    .cloned()
                    .collect();
                let pool_scenarios = self.list_scenarios_in_conn(&conn, tournament.id, "pool")?;
                let in_pools_phase = tournament.status == TournamentStatus::Started
                    && tournament.pools_finalized_at.is_none()
                    && tournament.structure.uses_pools();
                let in_final_pool_phase = tournament.status == TournamentStatus::Started
                    && tournament.structure == TournamentStructure::PoolsFinal
                    && tournament.pools_finalized_at.is_some();

                let mut pools = if in_pools_phase {
                    self.list_pools_in_conn(&conn, tournament.id)?
                } else if in_final_pool_phase {
                    self.list_pools_in_conn(&conn, tournament.id)?
                        .into_iter()
                        .filter(|pool| is_final_pool(&tournament, pool))
                        .collect()
                } else {
                    Vec::new()
                };

                let army_visible = if in_pools_phase || in_final_pool_phase {
                    army_visible_player_keys(&tournament, &registrations, &pools)
                } else {
                    HashSet::new()
                };

                for pool in &mut pools {
                    for player in &mut pool.players {
                        let key = normalize_name(&player.player_name);
                        if !army_visible.contains(&key) {
                            player.army_id = None;
                        }
                    }
                }

                let final_pool_ids: HashSet<i64> = if in_final_pool_phase {
                    pools.iter().map(|pool| pool.id).collect()
                } else {
                    HashSet::new()
                };
                let pool_matches: Vec<_> = if in_pools_phase {
                    matches
                        .into_iter()
                        .filter(|m| m.phase == TournamentPhase::Pool)
                        .collect()
                } else if in_final_pool_phase {
                    matches
                        .into_iter()
                        .filter(|m| {
                            m.phase == TournamentPhase::Pool
                                && m.pool_id.is_some_and(|id| final_pool_ids.contains(&id))
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                let registration_previews = if matches!(
                    tournament.status,
                    TournamentStatus::RegistrationOpen | TournamentStatus::RegistrationClosed
                ) || in_pools_phase
                    || in_final_pool_phase
                {
                    registrations
                        .iter()
                        .filter(|registration| {
                            matches!(
                                registration.status,
                                RegistrationStatus::Pending
                                    | RegistrationStatus::Approved
                                    | RegistrationStatus::Waitlisted
                            )
                        })
                        .map(|registration| {
                            let key = normalize_name(&registration.player_name);
                            TournamentRegistrationPreview {
                                player_name: registration.player_name.clone(),
                                player_display_name: registration.player_display_name.clone(),
                                status: registration.status,
                                has_army_lists: registration.has_army_lists,
                                has_army_list_2: registration.has_army_list_2,
                                army_list_1_validated: registration.army_list_1_validated,
                                army_list_2_validated: registration.army_list_2_validated,
                                army_id: if army_visible.contains(&key) {
                                    registration.army_id
                                } else {
                                    None
                                },
                            }
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                Ok(TournamentListEntry {
                    tournament,
                    registered_count,
                    waitlist_count,
                    display_status,
                    top_four,
                    bracket_matches,
                    pool_matches,
                    pool_scenarios,
                    pools,
                    registrations: registration_previews,
                    my_registration: None,
                    my_upcoming_matches: Vec::new(),
                })
            })
            .collect()
    }

    pub fn create(&self, request: &CreateTournamentRequest) -> Result<Tournament> {
        let name = request.name.trim();
        if name.is_empty() {
            bail!("indiquez un nom de tournoi");
        }

        let bracket_format = BracketFormat::parse(&request.bracket_format)
            .ok_or_else(|| anyhow::anyhow!("format d'arbre invalide"))?;
        let (pool_count, qualified_per_pool) = match bracket_format {
            BracketFormat::RoundOf16Full => (8_u8, 2_u8),
            BracketFormat::QuartersDirect => (4, 2),
            BracketFormat::RoundOf16 => (4, DEFAULT_QUALIFIED_PER_POOL),
        };

        let now = now_unix();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "
            INSERT INTO tournaments (
                name, status, pool_count, bracket_format, structure,
                swiss_rounds, qualified_per_pool, created_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            ",
            params![
                name,
                TournamentStatus::Draft.as_str(),
                pool_count,
                bracket_format.as_str(),
                TournamentStructure::PoolsBracket.as_str(),
                DEFAULT_SWISS_ROUNDS,
                qualified_per_pool,
                now,
            ],
        )?;
        let id = conn.last_insert_rowid();
        self.get_in_conn(&conn, id)?
            .context("tournoi introuvable après création")
    }

    pub fn update_details(
        &self,
        tournament_id: i64,
        request: &UpdateTournamentDetailsRequest,
    ) -> Result<Tournament> {
        let name = request.name.trim();
        if name.is_empty() {
            bail!("indiquez un nom de tournoi");
        }
        let description = request.description.trim();

        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        if let Some(pools_end_at) = request.pools_end_at {
            if tournament.status != TournamentStatus::Started {
                bail!("la date de fin des poules n'est modifiable qu'une fois le tournoi démarré");
            }
            if !tournament.structure.uses_pools() {
                bail!("ce format n'utilise pas de poules");
            }
            if tournament.pools_finalized_at.is_some() {
                bail!("les poules sont déjà clôturées");
            }
            if pools_end_at < 31_536_000 {
                bail!("date de fin des poules invalide");
            }
            let updated = conn.execute(
                "
                UPDATE tournaments
                SET name = ?1, description = ?2, pools_end_at = ?3
                WHERE id = ?4
                ",
                params![name, description, pools_end_at, tournament_id],
            )?;
            if updated == 0 {
                bail!("tournoi introuvable");
            }
        } else {
            let updated = conn.execute(
                "
                UPDATE tournaments
                SET name = ?1, description = ?2
                WHERE id = ?3
                ",
                params![name, description, tournament_id],
            )?;
            if updated == 0 {
                bail!("tournoi introuvable");
            }
        }
        self.get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable après mise à jour")
    }

    pub fn update_format(
        &self,
        tournament_id: i64,
        request: &UpdateTournamentFormatRequest,
    ) -> Result<Tournament> {
        let structure = TournamentStructure::parse(&request.structure)
            .ok_or_else(|| anyhow::anyhow!("format de tournoi invalide"))?;

        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        match tournament.status {
            TournamentStatus::Draft
            | TournamentStatus::RegistrationOpen
            | TournamentStatus::RegistrationClosed => {}
            TournamentStatus::Started | TournamentStatus::Completed => {
                bail!("impossible de modifier le format après le démarrage du tournoi");
            }
        }

        let registrations = self.list_registrations_in_conn(&conn, tournament_id)?;
        let approved_count = registrations
            .iter()
            .filter(|r| r.status == RegistrationStatus::Approved)
            .count();
        let registered_count = registration_counts(&registrations).0 as usize;

        let swiss_rounds = request
            .swiss_rounds
            .unwrap_or(tournament.swiss_rounds.max(1));
        if !(1..=MAX_SWISS_ROUNDS).contains(&swiss_rounds) {
            bail!("nombre de rondes suisses invalide (1–{MAX_SWISS_ROUNDS})");
        }

        let pool_count = if structure.uses_pools() {
            let count = request
                .pool_count
                .unwrap_or_else(|| suggested_pool_count(registered_count));
            if !(2..=8).contains(&count) {
                bail!("nombre de poules invalide (2–8)");
            }
            count
        } else {
            tournament.pool_count.max(2)
        };

        let qualified_per_pool = if structure.uses_pools() {
            let count = request
                .qualified_per_pool
                .unwrap_or(DEFAULT_QUALIFIED_PER_POOL);
            if count < 1 || count as usize >= MAX_POOL_SIZE {
                bail!(
                    "nombre de qualifiés par poule invalide (1–{})",
                    MAX_POOL_SIZE - 1
                );
            }
            count
        } else {
            tournament.qualified_per_pool.max(1)
        };

        let bracket_format = if structure.uses_bracket() {
            bracket_format_for_pools(pool_count, qualified_per_pool)
        } else {
            tournament.bracket_format
        };

        let mut preview = tournament.clone();
        preview.structure = structure;
        preview.pool_count = pool_count;
        preview.swiss_rounds = swiss_rounds;
        preview.qualified_per_pool = qualified_per_pool;
        preview.bracket_format = bracket_format;
        let capacity = tournament_capacity(&preview);
        if approved_count > capacity {
            bail!(
                "trop de joueurs validés ({approved_count}) pour ce format (capacité {capacity})"
            );
        }

        conn.execute(
            "
            UPDATE tournaments
            SET structure = ?1, swiss_rounds = ?2, pool_count = ?3,
                qualified_per_pool = ?4, bracket_format = ?5
            WHERE id = ?6
            ",
            params![
                structure.as_str(),
                swiss_rounds,
                pool_count,
                qualified_per_pool,
                bracket_format.as_str(),
                tournament_id,
            ],
        )?;

        if structure == TournamentStructure::Swiss {
            self.extend_pool_scenarios_in_conn(&conn, tournament_id, swiss_rounds as usize)?;
        }

        self.get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable après mise à jour du format")
    }

    /// Désigne (ou retire) le validateur de listes. Possible uniquement avant le démarrage.
    pub fn set_list_validator(
        &self,
        tournament_id: i64,
        user_id: Option<i64>,
    ) -> Result<Tournament> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        match tournament.status {
            TournamentStatus::Draft
            | TournamentStatus::RegistrationOpen
            | TournamentStatus::RegistrationClosed => {}
            TournamentStatus::Started | TournamentStatus::Completed => {
                bail!("impossible de modifier le validateur après le démarrage du tournoi");
            }
        }

        if let Some(uid) = user_id {
            let already_registered: bool = conn.query_row(
                "
                SELECT EXISTS(
                    SELECT 1 FROM tournament_registrations
                    WHERE tournament_id = ?1
                      AND user_id = ?2
                      AND status IN ('pending', 'approved', 'waitlisted')
                )
                ",
                params![tournament_id, uid],
                |row| row.get(0),
            )?;
            if already_registered {
                bail!("cet utilisateur est déjà inscrit au tournoi");
            }
        }

        let updated = conn.execute(
            "
            UPDATE tournaments
            SET list_validator_user_id = ?1
            WHERE id = ?2
            ",
            params![user_id, tournament_id],
        )?;
        if updated == 0 {
            bail!("tournoi introuvable");
        }
        self.get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable après mise à jour")
    }

    /// Indique si un utilisateur est le validateur de listes du tournoi.
    pub fn is_list_validator(&self, tournament_id: i64, user_id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        Ok(tournament.list_validator_user_id == Some(user_id))
    }

    /// Vérifie qu'un joueur (par nom) n'est pas le validateur désigné.
    pub fn ensure_player_is_not_list_validator(
        &self,
        tournament_id: i64,
        player_user_id: Option<i64>,
    ) -> Result<()> {
        let Some(uid) = player_user_id else {
            return Ok(());
        };
        if self.is_list_validator(tournament_id, uid)? {
            bail!("le validateur de listes ne peut pas être inscrit au tournoi");
        }
        Ok(())
    }

    /// Supprime un tournoi tant que la phase de poules n'a pas démarré
    /// (`draft` / inscriptions ouvertes ou fermées).
    pub fn delete(&self, tournament_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        match tournament.status {
            TournamentStatus::Draft
            | TournamentStatus::RegistrationOpen
            | TournamentStatus::RegistrationClosed => {}
            TournamentStatus::Started | TournamentStatus::Completed => {
                bail!("impossible de supprimer un tournoi dont la phase de poules a démarré");
            }
        }

        let tx = conn.unchecked_transaction()?;

        tx.execute(
            "UPDATE matches SET tournament_id = NULL, tournament_phase = NULL WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM tournament_scenarios WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM tournament_matches WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "
            DELETE FROM pool_players
            WHERE pool_id IN (SELECT id FROM pools WHERE tournament_id = ?1)
            ",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM pools WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM tournament_players WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM tournament_registrations WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        let deleted = tx.execute(
            "DELETE FROM tournaments WHERE id = ?1",
            params![tournament_id],
        )?;
        if deleted == 0 {
            bail!("tournoi introuvable");
        }

        tx.commit()?;
        Ok(())
    }

    pub fn get(&self, id: i64) -> Result<Option<Tournament>> {
        let conn = self.conn.lock().unwrap();
        self.get_in_conn(&conn, id)
    }

    pub fn get_detail(&self, id: i64) -> Result<Option<TournamentDetail>> {
        let conn = self.conn.lock().unwrap();
        let Some(tournament) = self.get_in_conn(&conn, id)? else {
            return Ok(None);
        };

        let registrations = self.list_registrations_in_conn(&conn, id)?;
        let matches = self.list_matches_in_conn(&conn, id)?;
        let (registered_count, waitlist_count) = registration_counts(&registrations);
        let display_status = compute_display_status(&tournament, &matches);
        let mut top_four = if tournament.status == TournamentStatus::Completed {
            compute_top_four(&matches)
        } else {
            Vec::new()
        };
        enrich_top_four_armies(&mut top_four, &registrations);

        Ok(Some(TournamentDetail {
            registrations,
            players: self.list_snapshots_in_conn(&conn, id)?,
            pools: self.list_pools_in_conn(&conn, id)?,
            matches,
            tournament,
            registered_count,
            waitlist_count,
            display_status,
            top_four,
            pool_scenarios: self.list_scenarios_in_conn(&conn, id, "pool")?,
            final_pool_scenarios: self.list_scenarios_in_conn(&conn, id, "final_pool")?,
            bracket_scenario_pool: self.list_scenarios_in_conn(&conn, id, "bracket_pool")?,
            bracket_scenarios: self.list_scenarios_in_conn(&conn, id, "bracket")?,
        }))
    }

    pub fn open_registration(&self, id: i64) -> Result<Tournament> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, id)?
            .context("tournoi introuvable")?;
        if tournament.status != TournamentStatus::Draft
            && tournament.status != TournamentStatus::RegistrationClosed
        {
            bail!("impossible d'ouvrir les inscriptions dans cet état");
        }
        conn.execute(
            "UPDATE tournaments SET status = ?1 WHERE id = ?2",
            params![TournamentStatus::RegistrationOpen.as_str(), id],
        )?;
        self.get_in_conn(&conn, id)?.context("tournoi introuvable")
    }

    pub fn close_registration(&self, id: i64) -> Result<Tournament> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, id)?
            .context("tournoi introuvable")?;
        if tournament.status != TournamentStatus::RegistrationOpen {
            bail!("les inscriptions ne sont pas ouvertes");
        }
        conn.execute(
            "UPDATE tournaments SET status = ?1 WHERE id = ?2",
            params![TournamentStatus::RegistrationClosed.as_str(), id],
        )?;
        self.get_in_conn(&conn, id)?.context("tournoi introuvable")
    }

    pub fn register(
        &self,
        tournament_id: i64,
        player_name: &str,
        user_id: i64,
    ) -> Result<TournamentRegistration> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if tournament.status != TournamentStatus::RegistrationOpen {
            bail!("les inscriptions ne sont pas ouvertes");
        }
        if tournament.list_validator_user_id == Some(user_id) {
            bail!("le validateur de listes ne peut pas s'inscrire au tournoi");
        }

        let key = normalize_name(player_name);
        if self
            .registration_for_player_in_conn(&conn, tournament_id, &key)?
            .is_some()
        {
            bail!("vous êtes déjà inscrit à ce tournoi");
        }

        let now = now_unix();
        conn.execute(
            "
            INSERT INTO tournament_registrations
                (tournament_id, player_name_key, player_name, user_id, status, requested_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ",
            params![
                tournament_id,
                key,
                player_name,
                user_id,
                RegistrationStatus::Pending.as_str(),
                now,
            ],
        )?;
        let reg_id = crate::schema_rework::echoed_id(&conn)?;
        self.get_registration_in_conn(&conn, reg_id)?
            .context("inscription introuvable")
    }

    /// Étape 2 : saisir / modifier / supprimer les listes (liste 2 optionnelle).
    /// Listes vides → suppression ; le statut repasse en attente des listes.
    pub fn complete_registration_lists(
        &self,
        tournament_id: i64,
        player_name: &str,
        army_list_1: &str,
        army_list_2: &str,
        _army_id: Option<u32>,
    ) -> Result<TournamentRegistration> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if !matches!(
            tournament.status,
            TournamentStatus::RegistrationOpen
                | TournamentStatus::RegistrationClosed
                | TournamentStatus::Started
        ) {
            bail!("impossible de mettre à jour les listes pour ce tournoi");
        }

        let key = normalize_name(player_name);
        let registration = self
            .registration_for_player_in_conn(&conn, tournament_id, &key)?
            .context("inscription introuvable")?;
        if registration.status != RegistrationStatus::Pending
            && registration.status != RegistrationStatus::Waitlisted
            && registration.status != RegistrationStatus::Approved
        {
            bail!("cette inscription ne peut plus être modifiée");
        }
        if player_has_started_group_pool_match_in_conn(&conn, tournament_id, &tournament, &key)? {
            bail!("impossible de modifier les listes : un match de poule a déjà démarré");
        }

        let list1_opt = crate::army_list::normalize_army_list_code(army_list_1);
        let list2_opt = crate::army_list::normalize_army_list_code(army_list_2);

        if list1_opt.is_none() {
            if list2_opt.is_some() {
                bail!("indiquez la liste 1, ou laissez les deux listes vides pour les supprimer");
            }
            // Suppression des listes → en attente des listes.
            conn.execute(
                "
                UPDATE tournament_registrations
                SET army_id = NULL,
                    army_list_1 = NULL,
                    army_list_2 = NULL,
                    army_list_1_id = NULL,
                    army_list_2_id = NULL,
                    army_list_1_validated = 0,
                    army_list_2_validated = 0,
                    status = ?1,
                    reviewed_at = NULL,
                    reviewed_by = NULL,
                    waitlist_position = NULL
                WHERE id = ?2
                ",
                params![RegistrationStatus::Pending.as_str(), registration.id],
            )?;
            return self
                .get_registration_in_conn(&conn, registration.id)?
                .context("inscription introuvable");
        }

        let (list1, list2) = require_lists(army_list_1, army_list_2)?;
        let list1_entry = get_or_create_in_conn(&conn, &list1)?;
        let list2_id = list2
            .as_ref()
            .map(|code| get_or_create_in_conn(&conn, code).map(|entry| entry.id))
            .transpose()?;
        let army_id = list1_entry.army_id;
        let list2_stored = list2.as_deref().unwrap_or("");
        let list1_changed = registration.army_list_1.as_deref().unwrap_or("") != list1.as_str();
        let list2_changed = registration.army_list_2.as_deref().unwrap_or("") != list2_stored;
        let army_list_1_validated = if list1_changed {
            0_i64
        } else {
            i64::from(registration.army_list_1_validated)
        };
        let army_list_2_validated = if list2_changed || list2_stored.is_empty() {
            0_i64
        } else {
            i64::from(registration.army_list_2_validated)
        };

        conn.execute(
            "
            UPDATE tournament_registrations
            SET army_id = ?1,
                army_list_1 = ?2,
                army_list_2 = ?3,
                army_list_1_id = ?4,
                army_list_2_id = ?5,
                army_list_1_validated = ?6,
                army_list_2_validated = ?7
            WHERE id = ?8
            ",
            params![
                army_id,
                list1,
                list2_stored,
                list1_entry.id,
                list2_id,
                army_list_1_validated,
                army_list_2_validated,
                registration.id
            ],
        )?;
        let updated = self
            .get_registration_in_conn(&conn, registration.id)?
            .context("inscription introuvable")?;
        self.sync_registration_after_list_review(
            &conn,
            &updated,
            registration.reviewed_by.unwrap_or(0),
            now_unix(),
        )?;
        self.get_registration_in_conn(&conn, registration.id)?
            .context("inscription introuvable")
    }

    /// Se désinscrire tant que le tournoi n'a pas démarré.
    pub fn unregister(&self, tournament_id: i64, player_name: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        match tournament.status {
            TournamentStatus::Draft
            | TournamentStatus::RegistrationOpen
            | TournamentStatus::RegistrationClosed => {}
            _ => bail!("impossible de se désinscrire après le démarrage du tournoi"),
        }

        let key = normalize_name(player_name);
        let registration = self
            .registration_for_player_in_conn(&conn, tournament_id, &key)?
            .context("inscription introuvable")?;

        conn.execute(
            "DELETE FROM tournament_registrations WHERE id = ?1",
            params![registration.id],
        )?;
        self.compact_waitlist_in_conn(&conn, tournament_id)?;
        Ok(())
    }

    pub fn admin_register(
        &self,
        tournament_id: i64,
        player_name: &str,
        admin_id: i64,
        _army_id: u32,
        army_list_1: &str,
        army_list_2: &str,
    ) -> Result<TournamentRegistration> {
        let (list1, list2) = require_lists(army_list_1, army_list_2)?;
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if !matches!(
            tournament.status,
            TournamentStatus::RegistrationOpen | TournamentStatus::RegistrationClosed
        ) {
            bail!("inscriptions fermées pour ce tournoi");
        }

        let key = normalize_name(player_name);
        if self
            .registration_for_player_in_conn(&conn, tournament_id, &key)?
            .is_some()
        {
            bail!("ce joueur est déjà inscrit");
        }

        let list1_entry = get_or_create_in_conn(&conn, &list1)?;
        let list2_id = list2
            .as_ref()
            .map(|code| get_or_create_in_conn(&conn, code).map(|entry| entry.id))
            .transpose()?;
        let resolved_army_id = list1_entry.army_id;

        let now = now_unix();
        conn.execute(
            "
            INSERT INTO tournament_registrations
                (tournament_id, player_name_key, player_name, status, requested_at,
                 reviewed_at, reviewed_by, army_id, army_list_1, army_list_2,
                 army_list_1_id, army_list_2_id,
                 army_list_1_validated, army_list_2_validated)
            VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12)
            ",
            params![
                tournament_id,
                key,
                player_name,
                RegistrationStatus::Pending.as_str(),
                now,
                admin_id,
                resolved_army_id,
                list1,
                list2.as_deref().unwrap_or(""),
                list1_entry.id,
                list2_id,
                i64::from(list2.is_some()),
            ],
        )?;
        let reg_id = crate::schema_rework::echoed_id(&conn)?;
        let registration = self
            .get_registration_in_conn(&conn, reg_id)?
            .context("inscription introuvable")?;
        self.approve_registration(&conn, &registration, admin_id, now)?;
        self.get_registration_in_conn(&conn, reg_id)?
            .context("inscription introuvable")
    }

    /// Ajoute un joueur après démarrage dans une poule, puis recalcule les matchs à jouer.
    pub fn admin_add_to_pool(
        &self,
        tournament_id: i64,
        player_name: &str,
        admin_id: i64,
        army_list_1: &str,
        army_list_2: &str,
        pool_id: i64,
        start_rating: f64,
    ) -> Result<TournamentRegistration> {
        let (list1, list2) = require_lists(army_list_1, army_list_2)?;
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        if tournament.status != TournamentStatus::Started {
            bail!("le tournoi n'est pas démarré");
        }
        if tournament.pools_finalized_at.is_some() {
            bail!("impossible d'ajouter un joueur après la clôture des poules");
        }
        if !tournament.structure.uses_pools() {
            bail!("ce format n'utilise pas de poules");
        }

        let pool = self
            .list_pools_in_conn(&conn, tournament_id)?
            .into_iter()
            .find(|p| p.id == pool_id)
            .context("poule introuvable")?;
        if !is_group_pool(&tournament, &pool) {
            bail!("impossible d'ajouter un joueur dans cette poule");
        }
        if pool.players.len() >= MAX_POOL_SIZE {
            bail!("maximum {MAX_POOL_SIZE} joueurs par poule");
        }

        let key = normalize_name(player_name);
        if self
            .registration_for_player_in_conn(&conn, tournament_id, &key)?
            .is_some()
        {
            bail!("ce joueur est déjà inscrit");
        }

        let list1_entry = get_or_create_in_conn(&conn, &list1)?;
        let list2_id = list2
            .as_ref()
            .map(|code| get_or_create_in_conn(&conn, code).map(|entry| entry.id))
            .transpose()?;
        let resolved_army_id = list1_entry.army_id;
        let now = now_unix();
        let next_seed = pool
            .players
            .iter()
            .map(|p| p.seed)
            .max()
            .map(|s| s + 1)
            .unwrap_or(0);

        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "
            INSERT INTO tournament_registrations
                (tournament_id, player_name_key, player_name, status, requested_at,
                 reviewed_at, reviewed_by, army_id, army_list_1, army_list_2,
                 army_list_1_id, army_list_2_id,
                 army_list_1_validated, army_list_2_validated)
            VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12)
            ",
            params![
                tournament_id,
                key,
                player_name,
                RegistrationStatus::Approved.as_str(),
                now,
                admin_id,
                resolved_army_id,
                list1,
                list2.as_deref().unwrap_or(""),
                list1_entry.id,
                list2_id,
                i64::from(list2.is_some()),
            ],
        )?;
        let reg_id = crate::schema_rework::echoed_id(&tx)?;

        tx.execute(
            "
            INSERT INTO tournament_players
                (tournament_id, player_name_key, player_name, start_rating, bracket_rating)
            VALUES (?1, ?2, ?3, ?4, ?4)
            ",
            params![tournament_id, key, player_name, start_rating],
        )?;

        tx.execute(
            "
            INSERT INTO pool_players (pool_id, player_name_key, player_name, seed)
            VALUES (?1, ?2, ?3, ?4)
            ",
            params![pool_id, key, player_name, next_seed],
        )?;

        let pool_scenarios = self.list_scenarios_in_conn(&*tx, tournament_id, "pool")?;
        let expected = expected_pool_scenario_count(&tournament);
        if pool_scenarios.len() < expected {
            bail!("définissez les {expected} scénarios de poule avant d'ajouter un joueur");
        }
        let letter_to_id: HashMap<char, i64> = pool_scenarios
            .iter()
            .filter_map(|s| {
                let letter = s.slot.chars().next()?;
                Some((letter, s.scenario_id))
            })
            .collect();

        let mut updated_pool = pool;
        updated_pool.players = self.list_pool_players_in_conn(&*tx, pool_id, tournament_id)?;
        rebuild_pool_playable_matches(&*tx, tournament_id, &updated_pool, &letter_to_id)?;

        tx.commit()?;
        self.get_registration_in_conn(&conn, reg_id)?
            .context("inscription introuvable")
    }

    pub fn update_bracket_lists(
        &self,
        tournament_id: i64,
        player_name: &str,
        list1: &str,
        list2: &str,
    ) -> Result<TournamentRegistration> {
        let (list1, list2) = require_lists(list1, list2)?;
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if !matches!(
            tournament.structure,
            TournamentStructure::PoolsBracket | TournamentStructure::PoolsFinal
        ) {
            bail!("ce format n'utilise pas de listes de phase finale");
        }
        if tournament.pools_finalized_at.is_none() {
            bail!("les listes de phase finale sont disponibles après la finalisation des poules");
        }
        if tournament.status == TournamentStatus::Completed {
            bail!("tournoi terminé");
        }

        let key = normalize_name(player_name);
        if player_has_started_final_phase_match_in_conn(&conn, tournament_id, &tournament, &key)? {
            bail!("impossible de modifier les listes : un match de phase finale a déjà démarré");
        }

        let list1_entry = get_or_create_in_conn(&conn, &list1)?;
        let list2_id = list2
            .as_ref()
            .map(|code| get_or_create_in_conn(&conn, code).map(|entry| entry.id))
            .transpose()?;

        let updated = conn.execute(
            "
            UPDATE tournament_registrations
            SET bracket_list_1 = ?1,
                bracket_list_2 = ?2,
                bracket_list_1_id = ?3,
                bracket_list_2_id = ?4
            WHERE tournament_id = ?5 AND player_name_key = ?6
              AND status = 'approved'
            ",
            params![
                list1,
                list2.as_deref().unwrap_or(""),
                list1_entry.id,
                list2_id,
                tournament_id,
                key
            ],
        )?;
        if updated == 0 {
            bail!("inscription validée introuvable");
        }
        self.registration_for_player_in_conn(&conn, tournament_id, &key)?
            .context("inscription introuvable")
    }

    pub fn review_registration(
        &self,
        tournament_id: i64,
        registration_id: i64,
        action: &str,
        list_slot: u8,
        admin_id: i64,
    ) -> Result<TournamentRegistration> {
        let conn = self.conn.lock().unwrap();
        let registration = self
            .get_registration_in_conn(&conn, registration_id)?
            .context("inscription introuvable")?;
        if registration.tournament_id != tournament_id {
            bail!("inscription introuvable pour ce tournoi");
        }
        if list_slot != 1 && list_slot != 2 {
            bail!("liste invalide");
        }

        let now = now_unix();
        match action {
            "approved" => {
                let has_list = if list_slot == 1 {
                    registration_list_filled(&registration.army_list_1)
                } else {
                    registration_list_filled(&registration.army_list_2)
                };
                if !has_list {
                    bail!("cette liste n'est pas renseignée");
                }
                let column = if list_slot == 1 {
                    "army_list_1_validated"
                } else {
                    "army_list_2_validated"
                };
                conn.execute(
                    &format!("UPDATE tournament_registrations SET {column} = 1 WHERE id = ?1"),
                    params![registration_id],
                )?;
            }
            "rejected" => {
                if list_slot == 1 {
                    conn.execute(
                        "
                        UPDATE tournament_registrations
                        SET army_list_1 = NULL,
                            army_list_1_id = NULL,
                            army_list_1_validated = 0,
                            army_id = NULL
                        WHERE id = ?1
                        ",
                        params![registration_id],
                    )?;
                } else {
                    conn.execute(
                        "
                        UPDATE tournament_registrations
                        SET army_list_2 = NULL,
                            army_list_2_id = NULL,
                            army_list_2_validated = 0
                        WHERE id = ?1
                        ",
                        params![registration_id],
                    )?;
                }
            }
            _ => bail!("action invalide"),
        }

        let updated = self
            .get_registration_in_conn(&conn, registration_id)?
            .context("inscription introuvable")?;
        self.sync_registration_after_list_review(&conn, &updated, admin_id, now)?;
        self.get_registration_in_conn(&conn, registration_id)?
            .context("inscription introuvable")
    }

    fn sync_registration_after_list_review(
        &self,
        conn: &Connection,
        registration: &TournamentRegistration,
        admin_id: i64,
        now: u64,
    ) -> Result<()> {
        if registration_lists_fully_validated(registration) {
            if registration.status != RegistrationStatus::Approved
                && registration.status != RegistrationStatus::Waitlisted
            {
                self.approve_registration(conn, registration, admin_id, now)?;
            }
            return Ok(());
        }

        if registration.status == RegistrationStatus::Approved
            || registration.status == RegistrationStatus::Waitlisted
        {
            conn.execute(
                "
                UPDATE tournament_registrations
                SET status = ?1, reviewed_at = NULL, reviewed_by = NULL, waitlist_position = NULL
                WHERE id = ?2
                ",
                params![RegistrationStatus::Pending.as_str(), registration.id],
            )?;
            self.compact_waitlist_in_conn(conn, registration.tournament_id)?;
        }
        Ok(())
    }

    fn compact_waitlist_in_conn(&self, conn: &Connection, tournament_id: i64) -> Result<()> {
        let mut waitlisted = self.list_registrations_in_conn(conn, tournament_id)?;
        waitlisted.retain(|r| r.status == RegistrationStatus::Waitlisted);
        waitlisted.sort_by_key(|r| r.waitlist_position.unwrap_or(u32::MAX));
        for (index, reg) in waitlisted.iter().enumerate() {
            conn.execute(
                "UPDATE tournament_registrations SET waitlist_position = ?1 WHERE id = ?2",
                params![(index + 1) as u32, reg.id],
            )?;
        }
        Ok(())
    }

    fn approve_registration(
        &self,
        conn: &Connection,
        registration: &TournamentRegistration,
        admin_id: i64,
        now: u64,
    ) -> Result<()> {
        let tournament = self
            .get_in_conn(conn, registration.tournament_id)?
            .context("tournoi introuvable")?;

        let approved_count: i64 = conn.query_row(
            "
            SELECT COUNT(*) FROM tournament_registrations
            WHERE tournament_id = ?1 AND status = 'approved'
            ",
            params![registration.tournament_id],
            |row| row.get(0),
        )?;

        let waitlisted_count: i64 = conn.query_row(
            "
            SELECT COUNT(*) FROM tournament_registrations
            WHERE tournament_id = ?1 AND status = 'waitlisted'
            ",
            params![registration.tournament_id],
            |row| row.get(0),
        )?;

        if registration
            .army_list_1
            .as_ref()
            .map(|s| s.is_empty())
            .unwrap_or(true)
        {
            bail!("la liste 1 Army est requise pour valider l'inscription");
        }

        if registration.army_id.is_none() {
            bail!("sectorielle manquante pour valider l'inscription");
        }

        let capacity = tournament_capacity(&tournament) as i64;

        // Après démarrage, le joueur est déjà dans le tableau : on valide sans waitlist.
        let force_approve = tournament.status == TournamentStatus::Started;

        if !force_approve && approved_count >= capacity {
            let waitlist_position = waitlisted_count + 1;
            conn.execute(
                "
                UPDATE tournament_registrations
                SET status = ?1, reviewed_at = ?2, reviewed_by = ?3, waitlist_position = ?4
                WHERE id = ?5
                ",
                params![
                    RegistrationStatus::Waitlisted.as_str(),
                    now,
                    admin_id,
                    waitlist_position,
                    registration.id,
                ],
            )?;
            return Ok(());
        }

        conn.execute(
            "
            UPDATE tournament_registrations
            SET status = ?1, reviewed_at = ?2, reviewed_by = ?3, waitlist_position = NULL
            WHERE id = ?4
            ",
            params![
                RegistrationStatus::Approved.as_str(),
                now,
                admin_id,
                registration.id,
            ],
        )?;
        Ok(())
    }

    pub fn start(
        &self,
        tournament_id: i64,
        player_ratings: &[(String, f64)],
    ) -> Result<Tournament> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        if tournament.status != TournamentStatus::RegistrationClosed
            && tournament.status != TournamentStatus::RegistrationOpen
        {
            bail!("impossible de démarrer le tournoi dans cet état");
        }

        // pending + approved (waitlist hors scope : acceptation 1 par 1).
        let starters: Vec<(String, String)> = conn
            .prepare(
                "
            SELECT player_name_key, player_name FROM tournament_registrations
            WHERE tournament_id = ?1 AND status IN ('approved', 'pending')
            ",
            )?
            .query_map(params![tournament_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        if starters.is_empty() {
            bail!("aucun joueur à démarrer");
        }

        if tournament.list_validator_user_id.is_none() {
            bail!("désignez un validateur de listes avant de démarrer le tournoi");
        }

        let now = now_unix();
        let tx = conn.unchecked_transaction()?;

        for (key, name) in &starters {
            let rating = player_ratings
                .iter()
                .find(|(n, _)| normalize_name(n) == *key)
                .map(|(_, r)| *r)
                .unwrap_or(crate::player::DEFAULT_RATING);

            tx.execute(
                "
                INSERT INTO tournament_players
                    (tournament_id, player_name_key, player_name, start_rating, bracket_rating)
                VALUES (?1, ?2, ?3, ?4, ?4)
                ",
                params![tournament_id, key, name, rating],
            )?;
        }

        let pools_end_at = if tournament.structure.uses_pools() {
            Some(now + DEFAULT_POOLS_DURATION_SECS)
        } else {
            None
        };

        tx.execute(
            "
            UPDATE tournaments SET status = ?1, started_at = ?2, pools_end_at = ?3
            WHERE id = ?4
            ",
            params![
                TournamentStatus::Started.as_str(),
                now,
                pools_end_at,
                tournament_id
            ],
        )?;

        tx.commit()?;
        drop(conn);

        if tournament.structure.uses_pools() {
            self.draw_pools(tournament_id)?;
            let conn = self.conn.lock().unwrap();
            let scenarios = self.list_scenarios_in_conn(&conn, tournament_id, "pool")?;
            let expected = expected_pool_scenario_count(&tournament);
            drop(conn);
            if scenarios.len() >= expected {
                self.generate_pool_matches(tournament_id)?;
            }
        }

        self.get(tournament_id)?.context("tournoi introuvable")
    }

    /// Annule le démarrage : conserve inscriptions / listes / scénarios,
    /// efface joueurs démarrés, poules et matchs.
    pub fn unstart(&self, tournament_id: i64) -> Result<Tournament> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        if tournament.status != TournamentStatus::Started {
            bail!("le tournoi n'est pas démarré");
        }
        if tournament.pools_finalized_at.is_some() {
            bail!("impossible d'annuler : les poules sont déjà clôturées");
        }

        let progressed: i64 = conn.query_row(
            "
            SELECT COUNT(*) FROM tournament_matches
            WHERE tournament_id = ?1
              AND (
                status != 'scheduled'
                OR elo_match_id IS NOT NULL
                OR is_forfeit != 0
                OR is_unplayed != 0
              )
            ",
            params![tournament_id],
            |row| row.get(0),
        )?;
        if progressed > 0 {
            bail!("impossible d'annuler : des matchs ont déjà progressé");
        }

        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE matches SET tournament_id = NULL, tournament_phase = NULL WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM tournament_matches WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "
            DELETE FROM pool_players
            WHERE pool_id IN (SELECT id FROM pools WHERE tournament_id = ?1)
            ",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM pools WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM tournament_players WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        tx.execute(
            "
            UPDATE tournaments
            SET status = ?1, started_at = NULL, pools_finalized_at = NULL, pools_end_at = NULL
            WHERE id = ?2
            ",
            params![TournamentStatus::RegistrationClosed.as_str(), tournament_id],
        )?;
        tx.commit()?;

        self.get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")
    }

    pub fn setup_pools(
        &self,
        tournament_id: i64,
        request: &SetupPoolsRequest,
    ) -> Result<Vec<Pool>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        if tournament.status != TournamentStatus::Started {
            bail!("le tournoi n'est pas démarré");
        }
        if !tournament.structure.uses_pools() {
            bail!("ce format n'utilise pas de poules");
        }

        if request.pools.len() != tournament.pool_count as usize {
            bail!(
                "attendu {} poules, reçu {}",
                tournament.pool_count,
                request.pools.len()
            );
        }

        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM tournament_matches WHERE tournament_id = ?1 AND phase = 'pool'",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM pool_players WHERE pool_id IN (SELECT id FROM pools WHERE tournament_id = ?1)",
            params![tournament_id],
        )?;
        tx.execute(
            "DELETE FROM pools WHERE tournament_id = ?1",
            params![tournament_id],
        )?;

        for pool_setup in &request.pools {
            if pool_setup.players.len() > 6 {
                bail!("maximum 6 joueurs par poule");
            }
            tx.execute(
                "
                INSERT INTO pools (tournament_id, name, position)
                VALUES (?1, ?2, ?3)
                ",
                params![tournament_id, pool_setup.name, pool_setup.position],
            )?;
            let pool_id = tx.last_insert_rowid();

            for (seed, player_name) in pool_setup.players.iter().enumerate() {
                let key = normalize_name(player_name);
                tx.execute(
                    "
                    INSERT INTO pool_players (pool_id, player_name_key, player_name, seed)
                    VALUES (?1, ?2, ?3, ?4)
                    ",
                    params![pool_id, key, player_name, seed as u8],
                )?;
            }
        }

        tx.commit()?;
        self.list_pools_in_conn(&conn, tournament_id)
    }

    pub fn draw_pools(&self, tournament_id: i64) -> Result<Vec<Pool>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if tournament.status != TournamentStatus::Started {
            bail!("le tournoi n'est pas démarré");
        }
        if !tournament.structure.uses_pools() {
            bail!("ce format n'utilise pas de poules");
        }

        let snapshots = self.list_snapshots_in_conn(&conn, tournament_id)?;
        if snapshots.is_empty() {
            bail!("aucun joueur démarré");
        }

        let ranked: Vec<(String, f64)> = snapshots
            .into_iter()
            .map(|s| (s.player_name, s.start_rating))
            .collect();
        let drawn = draw_seeded_pools(&ranked, tournament.pool_count as usize);
        let letters = "ABCDEFGH";
        let pools: Vec<PoolSetup> = drawn
            .into_iter()
            .enumerate()
            .map(|(index, players)| PoolSetup {
                name: format!("Poule {}", letters.chars().nth(index).unwrap_or('?')),
                position: (index + 1) as u8,
                players,
            })
            .collect();

        drop(conn);
        self.setup_pools(tournament_id, &SetupPoolsRequest { pools })
    }

    pub fn set_pool_scenarios(
        &self,
        tournament_id: i64,
        scenario_ids: &[i64],
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        let expected = expected_pool_scenario_count(&tournament);
        drop(conn);
        if scenario_ids.len() != expected {
            bail!("il faut exactement {expected} scénario(s)");
        }
        let letters = pool_scenario_slot_letters(expected);
        let slots: Vec<String> = letters.iter().map(char::to_string).collect();
        let slot_refs: Vec<&str> = slots.iter().map(String::as_str).collect();
        self.replace_scenario_kind(tournament_id, "pool", scenario_ids, &slot_refs)
    }

    pub fn draw_pool_scenarios(&self, tournament_id: i64) -> Result<Vec<TournamentScenarioSlot>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        let count = expected_pool_scenario_count(&tournament);
        drop(conn);
        let ids = self.pick_random_scenario_ids(count)?;
        self.set_pool_scenarios(tournament_id, &ids)
    }

    pub fn reroll_pool_scenario(
        &self,
        tournament_id: i64,
        letter: &str,
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let letter = letter.trim().to_uppercase();
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        let allowed = pool_scenario_slot_letters(expected_pool_scenario_count(&tournament));
        if !allowed.iter().any(|c| c.to_string() == letter) {
            bail!("lettre de scénario invalide");
        }
        let current = self.list_scenarios_in_conn(&conn, tournament_id, "pool")?;
        let used: Vec<i64> = current.iter().map(|s| s.scenario_id).collect();
        let new_id = self.pick_random_scenario_excluding(&conn, &used)?;
        conn.execute(
            "
            INSERT INTO tournament_scenarios (tournament_id, kind, slot, scenario_id)
            VALUES (?1, 'pool', ?2, ?3)
            ON CONFLICT(tournament_id, kind, slot) DO UPDATE SET scenario_id = excluded.scenario_id
            ",
            params![tournament_id, letter, new_id],
        )?;
        self.list_scenarios_in_conn(&conn, tournament_id, "pool")
    }

    pub fn set_bracket_scenario_pool(
        &self,
        tournament_id: i64,
        scenario_ids: &[i64],
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if !tournament.structure.uses_bracket() {
            bail!("ce format n'utilise pas d'arbre");
        }
        if tournament.pools_finalized_at.is_none() {
            bail!("finalisez les poules avant de choisir les scénarios d'arbre");
        }
        let expected = bracket_scenario_phases(tournament.bracket_format).len();
        if scenario_ids.len() != expected {
            bail!("il faut exactement {expected} scénarios pour l'arbre");
        }
        drop(conn);
        let slots: Vec<String> = (0..expected).map(|i| i.to_string()).collect();
        let slot_refs: Vec<&str> = slots.iter().map(String::as_str).collect();
        // Clear any previous phase assignment when re-picking the pool.
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "DELETE FROM tournament_scenarios WHERE tournament_id = ?1 AND kind = 'bracket'",
                params![tournament_id],
            )?;
        }
        self.replace_scenario_kind(tournament_id, "bracket_pool", scenario_ids, &slot_refs)
    }

    pub fn draw_bracket_scenario_pool(
        &self,
        tournament_id: i64,
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        let count = bracket_scenario_phases(tournament.bracket_format).len();
        drop(conn);
        let ids = self.pick_random_scenario_ids(count)?;
        self.set_bracket_scenario_pool(tournament_id, &ids)
    }

    pub fn reroll_bracket_scenario_pool_slot(
        &self,
        tournament_id: i64,
        slot: &str,
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        let expected = bracket_scenario_phases(tournament.bracket_format).len();
        let index: usize = slot
            .parse()
            .map_err(|_| anyhow::anyhow!("slot d'arbre invalide"))?;
        if index >= expected {
            bail!("slot d'arbre invalide");
        }
        let current = self.list_scenarios_in_conn(&conn, tournament_id, "bracket_pool")?;
        let used: Vec<i64> = current.iter().map(|s| s.scenario_id).collect();
        let new_id = self.pick_random_scenario_excluding(&conn, &used)?;
        conn.execute(
            "
            INSERT INTO tournament_scenarios (tournament_id, kind, slot, scenario_id)
            VALUES (?1, 'bracket_pool', ?2, ?3)
            ON CONFLICT(tournament_id, kind, slot) DO UPDATE SET scenario_id = excluded.scenario_id
            ",
            params![tournament_id, index.to_string(), new_id],
        )?;
        // Invalidate prior phase assignment
        conn.execute(
            "DELETE FROM tournament_scenarios WHERE tournament_id = ?1 AND kind = 'bracket'",
            params![tournament_id],
        )?;
        self.list_scenarios_in_conn(&conn, tournament_id, "bracket_pool")
    }

    /// Mélange le pool de 4 scénarios et les assigne aux tours d'arbre + matchs.
    pub fn assign_bracket_scenarios(
        &self,
        tournament_id: i64,
    ) -> Result<Vec<TournamentScenarioSlot>> {
        use rand::seq::SliceRandom;

        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        let phases = bracket_scenario_phases(tournament.bracket_format);
        let mut pool = self.list_scenarios_in_conn(&conn, tournament_id, "bracket_pool")?;
        if pool.len() != phases.len() {
            bail!("choisissez d'abord {} scénarios pour l'arbre", phases.len());
        }
        pool.shuffle(&mut rand::rng());

        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM tournament_scenarios WHERE tournament_id = ?1 AND kind = 'bracket'",
            params![tournament_id],
        )?;
        for (phase, slot) in phases.iter().zip(pool.iter()) {
            tx.execute(
                "
                INSERT INTO tournament_scenarios (tournament_id, kind, slot, scenario_id)
                VALUES (?1, 'bracket', ?2, ?3)
                ",
                params![tournament_id, phase.as_str(), slot.scenario_id],
            )?;
            tx.execute(
                "
                UPDATE tournament_matches
                SET scenario_id = ?1, scenario_other = NULL
                WHERE tournament_id = ?2 AND phase = ?3
                ",
                params![slot.scenario_id, tournament_id, phase.as_str()],
            )?;
        }
        tx.commit()?;
        self.list_scenarios_in_conn(&conn, tournament_id, "bracket")
    }

    pub fn generate_pool_matches(&self, tournament_id: i64) -> Result<Vec<TournamentMatch>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if !tournament.structure.uses_pools() {
            bail!("ce format n'utilise pas de matchs de poule");
        }
        let pools = self.list_pools_in_conn(&conn, tournament_id)?;
        let regenerate_all = tournament.pools_finalized_at.is_none();

        let group_letter_to_id = if regenerate_all {
            let pool_scenarios = self.list_scenarios_in_conn(&conn, tournament_id, "pool")?;
            let expected = expected_pool_scenario_count(&tournament);
            if pool_scenarios.len() < expected {
                bail!("définissez les {expected} scénarios de poule avant de générer les matchs");
            }
            Some(scenario_letter_map(&pool_scenarios))
        } else {
            None
        };

        let final_letter_to_id = if !regenerate_all
            && tournament.structure == TournamentStructure::PoolsFinal
        {
            let final_pool = pools
                .iter()
                .find(|pool| !is_group_pool(&tournament, pool))
                .context("poule finale introuvable")?;
            let n = final_pool.players.len().max(2);
            let expected = pool_scenario_slot_letters(n).len();
            let final_scenarios =
                self.list_scenarios_in_conn(&conn, tournament_id, "final_pool")?;
            if final_scenarios.len() < expected {
                bail!(
                    "définissez les {expected} scénarios de poule finale avant de générer les matchs"
                );
            }
            Some(scenario_letter_map(&final_scenarios))
        } else {
            None
        };

        let tx = conn.unchecked_transaction()?;
        if regenerate_all {
            tx.execute(
                "DELETE FROM tournament_matches WHERE tournament_id = ?1 AND phase = 'pool'",
                params![tournament_id],
            )?;
        }

        for pool in &pools {
            let is_group = is_group_pool(&tournament, pool);
            if regenerate_all {
                if !is_group {
                    continue;
                }
                let letter_to_id = group_letter_to_id.as_ref().unwrap();
                insert_round_robin_matches(&*tx, tournament_id, pool, letter_to_id)?;
                continue;
            }
            if is_group {
                continue;
            }
            let existing: i64 = tx.query_row(
                "
                SELECT COUNT(*) FROM tournament_matches
                WHERE tournament_id = ?1 AND pool_id = ?2
                ",
                params![tournament_id, pool.id],
                |row| row.get(0),
            )?;
            if existing > 0 {
                continue;
            }
            let letter_to_id = final_letter_to_id
                .as_ref()
                .context("scénarios de poule finale manquants")?;
            insert_round_robin_matches(&*tx, tournament_id, pool, letter_to_id)?;
        }

        tx.commit()?;
        self.list_matches_in_conn(&conn, tournament_id)
    }

    pub fn set_final_pool_scenarios(
        &self,
        tournament_id: i64,
        scenario_ids: &[i64],
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if tournament.structure != TournamentStructure::PoolsFinal {
            bail!("ce format n'utilise pas de poule finale");
        }
        if tournament.pools_finalized_at.is_none() {
            bail!("finalisez les poules avant de choisir les scénarios de poule finale");
        }
        let pools = self.list_pools_in_conn(&conn, tournament_id)?;
        let final_pool = pools
            .iter()
            .find(|pool| !is_group_pool(&tournament, pool))
            .context("poule finale introuvable")?;
        let n = final_pool.players.len().max(2);
        let expected = pool_scenario_slot_letters(n).len();
        if scenario_ids.len() != expected {
            bail!("il faut exactement {expected} scénario(s) pour la poule finale");
        }
        // Régénération : supprimer les matchs existants de la poule finale.
        conn.execute(
            "DELETE FROM tournament_matches WHERE tournament_id = ?1 AND pool_id = ?2",
            params![tournament_id, final_pool.id],
        )?;
        drop(conn);
        let letters = pool_scenario_slot_letters(expected);
        let slots: Vec<String> = letters.iter().map(char::to_string).collect();
        let slot_refs: Vec<&str> = slots.iter().map(String::as_str).collect();
        self.replace_scenario_kind(tournament_id, "final_pool", scenario_ids, &slot_refs)
    }

    pub fn draw_final_pool_scenarios(
        &self,
        tournament_id: i64,
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if tournament.structure != TournamentStructure::PoolsFinal {
            bail!("ce format n'utilise pas de poule finale");
        }
        if tournament.pools_finalized_at.is_none() {
            bail!("finalisez les poules avant de choisir les scénarios de poule finale");
        }
        let pools = self.list_pools_in_conn(&conn, tournament_id)?;
        let final_pool = pools
            .iter()
            .find(|pool| !is_group_pool(&tournament, pool))
            .context("poule finale introuvable")?;
        let n = final_pool.players.len().max(2);
        let count = pool_scenario_slot_letters(n).len();
        drop(conn);
        let ids = self.pick_random_scenario_ids(count)?;
        self.set_final_pool_scenarios(tournament_id, &ids)
    }

    pub fn reroll_final_pool_scenario(
        &self,
        tournament_id: i64,
        letter: &str,
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let letter = letter.trim().to_uppercase();
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if tournament.structure != TournamentStructure::PoolsFinal {
            bail!("ce format n'utilise pas de poule finale");
        }
        if tournament.pools_finalized_at.is_none() {
            bail!("finalisez les poules avant de choisir les scénarios de poule finale");
        }
        let pools = self.list_pools_in_conn(&conn, tournament_id)?;
        let final_pool = pools
            .iter()
            .find(|pool| !is_group_pool(&tournament, pool))
            .context("poule finale introuvable")?;
        let n = final_pool.players.len().max(2);
        let allowed = pool_scenario_slot_letters(n);
        if !allowed.iter().any(|c| c.to_string() == letter) {
            bail!("lettre de scénario invalide");
        }
        let current = self.list_scenarios_in_conn(&conn, tournament_id, "final_pool")?;
        let used: Vec<i64> = current.iter().map(|s| s.scenario_id).collect();
        let new_id = self.pick_random_scenario_excluding(&conn, &used)?;
        conn.execute(
            "
            INSERT INTO tournament_scenarios (tournament_id, kind, slot, scenario_id)
            VALUES (?1, 'final_pool', ?2, ?3)
            ON CONFLICT(tournament_id, kind, slot) DO UPDATE SET scenario_id = excluded.scenario_id
            ",
            params![tournament_id, letter, new_id],
        )?;
        conn.execute(
            "DELETE FROM tournament_matches WHERE tournament_id = ?1 AND pool_id = ?2",
            params![tournament_id, final_pool.id],
        )?;
        self.list_scenarios_in_conn(&conn, tournament_id, "final_pool")
    }

    pub fn get_match(&self, match_id: i64) -> Result<Option<TournamentMatch>> {
        let conn = self.conn.lock().unwrap();
        self.get_match_in_conn(&conn, match_id)
    }

    /// Enregistre les listes choisies pour un match (pendant la partie, avant le résultat).
    pub fn set_match_list_slots(
        &self,
        match_id: i64,
        player1_list_slot: u8,
        player2_list_slot: u8,
    ) -> Result<TournamentMatch> {
        let conn = self.conn.lock().unwrap();
        let tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;
        let p1 = tm.player1.as_ref().context("joueur 1 manquant")?;
        let p2 = tm.player2.as_ref().context("joueur 2 manquant")?;

        let reg1 = self
            .registration_for_player_in_conn(&conn, tm.tournament_id, &normalize_name(p1))?
            .context("inscription du joueur 1 introuvable")?;
        let reg2 = self
            .registration_for_player_in_conn(&conn, tm.tournament_id, &normalize_name(p2))?
            .context("inscription du joueur 2 introuvable")?;

        let use_final_lists = match_uses_final_phase_lists_in_conn(&conn, &tm)?;
        if use_final_lists {
            require_final_phase_lists(&reg1, &reg2)?;
        }

        let code1 = registration_list_for_slot(&reg1, use_final_lists, player1_list_slot)?;
        let code2 = registration_list_for_slot(&reg2, use_final_lists, player2_list_slot)?;
        let id1 = get_or_create_in_conn(&conn, &code1)?.id;
        let id2 = get_or_create_in_conn(&conn, &code2)?.id;

        conn.execute(
            "
            UPDATE tournament_matches SET
                player1_army_list_code = ?1,
                player2_army_list_code = ?2,
                player1_army_list_id = ?3,
                player2_army_list_id = ?4
            WHERE id = ?5
            ",
            params![code1, code2, id1, id2, match_id],
        )?;
        drop(conn);
        self.get_match(match_id)?.context("match introuvable")
    }

    pub fn list_matches(&self, tournament_id: i64) -> Result<Vec<TournamentMatch>> {
        let conn = self.conn.lock().unwrap();
        self.list_matches_in_conn(&conn, tournament_id)
    }

    pub fn list_pools(&self, tournament_id: i64) -> Result<Vec<Pool>> {
        let conn = self.conn.lock().unwrap();
        self.list_pools_in_conn(&conn, tournament_id)
    }

    pub fn list_registrations(&self, tournament_id: i64) -> Result<Vec<TournamentRegistration>> {
        let conn = self.conn.lock().unwrap();
        self.list_registrations_in_conn(&conn, tournament_id)
    }

    pub fn get_registration_for_player(
        &self,
        tournament_id: i64,
        player_name: &str,
    ) -> Result<Option<TournamentRegistration>> {
        let conn = self.conn.lock().unwrap();
        self.registration_for_player_in_conn(&conn, tournament_id, &normalize_name(player_name))
    }

    pub fn submit_match(
        &self,
        match_id: i64,
        request: &SubmitMatchRequest,
        user_id: i64,
        is_admin: bool,
        user_player_name: Option<&str>,
        k_factor: f64,
    ) -> Result<TournamentMatch> {
        let was_unplayed = {
            let conn = self.conn.lock().unwrap();
            self.get_match_in_conn(&conn, match_id)?
                .context("match introuvable")?
                .is_unplayed
        };
        if was_unplayed {
            self.reopen_unplayed(match_id)?;
        }

        let conn = self.conn.lock().unwrap();
        let mut tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;

        if tm.status != TournamentMatchStatus::Scheduled
            && tm.status != TournamentMatchStatus::Submitted
        {
            bail!("ce match ne peut plus être modifié");
        }

        let p1 = tm.player1.clone().context("joueur 1 manquant")?;
        let p2 = tm.player2.clone().context("joueur 2 manquant")?;

        if !is_admin {
            let player_name = user_player_name.context("compte joueur requis")?;
            if normalize_name(player_name) != normalize_name(&p1)
                && normalize_name(player_name) != normalize_name(&p2)
            {
                bail!("vous ne participez pas à ce match");
            }
        }

        let reg1 = self
            .registration_for_player_in_conn(&conn, tm.tournament_id, &normalize_name(&p1))?
            .context("inscription du joueur 1 introuvable")?;
        let reg2 = self
            .registration_for_player_in_conn(&conn, tm.tournament_id, &normalize_name(&p2))?
            .context("inscription du joueur 2 introuvable")?;

        let use_final_lists = match_uses_final_phase_lists_in_conn(&conn, &tm)?;
        let (list1, list2) = match (request.player1_list_slot, request.player2_list_slot) {
            (Some(slot1), Some(slot2)) => {
                if use_final_lists {
                    require_final_phase_lists(&reg1, &reg2)?;
                }
                (
                    Some(registration_list_for_slot(&reg1, use_final_lists, slot1)?),
                    Some(registration_list_for_slot(&reg2, use_final_lists, slot2)?),
                )
            }
            (None, None) if is_admin => (None, None),
            _ => bail!("choisissez la liste de chaque joueur (1 ou 2)"),
        };

        if request.player1_objectives > 10 || request.player2_objectives > 10 {
            bail!("objectifs invalides");
        }

        let outcome = if request.player1_objectives > request.player2_objectives {
            MatchOutcome::Player1Win
        } else if request.player2_objectives > request.player1_objectives {
            MatchOutcome::Player2Win
        } else {
            MatchOutcome::Draw
        };

        let tp1 = tournament_points_for_player(
            outcome,
            true,
            request.player1_objectives,
            request.player2_objectives,
            false,
        );
        let tp2 = tournament_points_for_player(
            outcome,
            false,
            request.player1_objectives,
            request.player2_objectives,
            false,
        );

        let (rating1, rating2) = self.ratings_for_match_in_conn(&conn, &tm, k_factor)?;
        let (delta1, delta2) = if tm.phase == TournamentPhase::Pool {
            compute_elo_deltas(rating1, rating2, outcome, k_factor)
        } else {
            compute_elo_deltas(rating1, rating2, outcome, k_factor)
        };

        let now = now_unix();
        let auto_confirm = is_admin;
        let player1_army_id =
            registration_army_id_in_conn(&conn, tm.tournament_id, &p1)?.or(request.player1_army_id);
        let player2_army_id =
            registration_army_id_in_conn(&conn, tm.tournament_id, &p2)?.or(request.player2_army_id);
        let scenario_other = request
            .scenario_other
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);

        if request.scenario_id.is_some() && scenario_other.is_some() {
            anyhow::bail!("choisissez un scénario du catalogue ou un texte libre, pas les deux");
        }

        if let Some(id) = request.scenario_id {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM scenarios WHERE id = ?1)",
                params![id],
                |row| row.get(0),
            )?;
            if !exists {
                anyhow::bail!("scénario introuvable");
            }
            conn.execute(
                "UPDATE scenarios SET usage_count = usage_count + 1 WHERE id = ?1",
                params![id],
            )?;
        }

        let list1_id = list1
            .as_ref()
            .map(|code| get_or_create_in_conn(&conn, code).map(|entry| entry.id))
            .transpose()?;
        let list2_id = list2
            .as_ref()
            .map(|code| get_or_create_in_conn(&conn, code).map(|entry| entry.id))
            .transpose()?;

        conn.execute(
            "
            UPDATE tournament_matches SET
                player1_objectives = ?1, player2_objectives = ?2,
                player1_survivors = ?3, player2_survivors = ?4,
                player1_tournament_points = ?5, player2_tournament_points = ?6,
                outcome = ?7, is_forfeit = 0, is_unplayed = 0, forfeit_player = NULL,
                player1_elo_delta = ?8, player2_elo_delta = ?9,
                player1_rating_used = ?10, player2_rating_used = ?11,
                status = ?12, submitted_by_user_id = ?13, submitted_at = ?14,
                confirmed_by_user_id = ?15, confirmed_at = ?16,
                scenario_id = ?17, scenario_other = ?18,
                player1_army_id = ?19, player2_army_id = ?20,
                player1_army_list_code = ?21, player2_army_list_code = ?22,
                player1_army_list_id = ?23, player2_army_list_id = ?24,
                played_at = ?25
            WHERE id = ?26
            ",
            params![
                request.player1_objectives,
                request.player2_objectives,
                request.player1_survivors,
                request.player2_survivors,
                tp1,
                tp2,
                outcome_to_str(outcome),
                delta1,
                delta2,
                rating1,
                rating2,
                if auto_confirm {
                    TournamentMatchStatus::Confirmed.as_str()
                } else {
                    TournamentMatchStatus::Submitted.as_str()
                },
                user_id,
                now,
                if auto_confirm {
                    Some(user_id)
                } else {
                    None::<i64>
                },
                if auto_confirm { Some(now) } else { None::<u64> },
                request.scenario_id,
                scenario_other,
                player1_army_id,
                player2_army_id,
                list1,
                list2,
                list1_id,
                list2_id,
                now,
                match_id,
            ],
        )?;

        tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;

        if auto_confirm {
            drop(conn);
            self.apply_confirmed_match(match_id, k_factor)?;
            return self.get_match(match_id)?.context("match introuvable");
        }

        Ok(tm)
    }

    pub fn confirm_match(
        &self,
        match_id: i64,
        user_id: i64,
        is_admin: bool,
        user_player_name: Option<&str>,
        k_factor: f64,
    ) -> Result<TournamentMatch> {
        let conn = self.conn.lock().unwrap();
        let tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;

        if tm.status != TournamentMatchStatus::Submitted {
            bail!("aucune soumission en attente");
        }

        if !is_admin {
            let player_name = user_player_name.context("compte joueur requis")?;
            let p1 = tm.player1.as_deref().unwrap_or("");
            let p2 = tm.player2.as_deref().unwrap_or("");
            let submitter = tm.submitted_by_user_id;
            let is_participant = normalize_name(player_name) == normalize_name(p1)
                || normalize_name(player_name) == normalize_name(p2);
            if !is_participant {
                bail!("seul un participant ou un admin peut confirmer");
            }
            if submitter == Some(user_id) {
                bail!("vous ne pouvez pas confirmer votre propre saisie");
            }
        }

        let now = now_unix();
        conn.execute(
            "
            UPDATE tournament_matches
            SET status = ?1, confirmed_by_user_id = ?2, confirmed_at = ?3
            WHERE id = ?4
            ",
            params![
                TournamentMatchStatus::Confirmed.as_str(),
                user_id,
                now,
                match_id,
            ],
        )?;
        drop(conn);

        self.apply_confirmed_match(match_id, k_factor)?;
        self.get_match(match_id)?.context("match introuvable")
    }

    /// Résultats soumis que ce joueur doit encore valider.
    pub fn list_pending_confirmations(
        &self,
        player_name: &str,
        user_id: i64,
    ) -> Result<Vec<PendingMatchConfirmation>> {
        let key = normalize_name(player_name);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "
            SELECT tm.id, tm.tournament_id, t.name, tm.player1, tm.player2
            FROM tournament_matches tm
            JOIN tournaments t ON t.id = tm.tournament_id
            WHERE tm.status = 'submitted'
              AND (
                LOWER(TRIM(COALESCE(tm.player1, ''))) = ?1
                OR LOWER(TRIM(COALESCE(tm.player2, ''))) = ?1
              )
              AND (tm.submitted_by_user_id IS NULL OR tm.submitted_by_user_id != ?2)
            ORDER BY COALESCE(tm.submitted_at, 0) DESC, tm.id DESC
            ",
        )?;
        let rows = stmt.query_map(params![key.clone(), user_id], |row| {
            let match_id: i64 = row.get(0)?;
            let tournament_id: i64 = row.get(1)?;
            let tournament_name: String = row.get(2)?;
            let player1: Option<String> = row.get(3)?;
            let player2: Option<String> = row.get(4)?;
            let opponent_name = if player1
                .as_deref()
                .is_some_and(|name| normalize_name(name) == key)
            {
                player2.unwrap_or_default()
            } else {
                player1.unwrap_or_default()
            };
            Ok(PendingMatchConfirmation {
                match_id,
                tournament_id,
                tournament_name,
                opponent_name,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn declare_forfeit(
        &self,
        match_id: i64,
        forfeit_player: &str,
        user_id: i64,
        is_admin: bool,
        user_player_name: Option<&str>,
    ) -> Result<TournamentMatch> {
        let conn = self.conn.lock().unwrap();
        let tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;

        let still_playable = matches!(
            tm.status,
            TournamentMatchStatus::Scheduled | TournamentMatchStatus::Submitted
        ) || tm.is_unplayed;
        if !still_playable {
            bail!("forfait impossible sur un match confirmé");
        }

        let p1 = tm.player1.clone().context("joueur 1 manquant")?;
        let p2 = tm.player2.clone().context("joueur 2 manquant")?;
        let ff_key = normalize_name(forfeit_player);

        if !is_admin {
            let player_name = user_player_name.context("compte joueur requis")?;
            if normalize_name(player_name) != ff_key {
                bail!("vous ne pouvez déclarer forfait que pour vous-même");
            }
            let is_participant = normalize_name(player_name) == normalize_name(&p1)
                || normalize_name(player_name) == normalize_name(&p2);
            if !is_participant {
                bail!("seul un participant ou un admin peut déclarer un forfait");
            }
        }

        let (winner, loser) = if ff_key == normalize_name(&p1) {
            (p2.clone(), p1.clone())
        } else if ff_key == normalize_name(&p2) {
            (p1.clone(), p2.clone())
        } else {
            bail!("joueur forfait invalide");
        };

        let now = now_unix();
        let player1_army_id = registration_army_id_in_conn(&conn, tm.tournament_id, &p1)?;
        let player2_army_id = registration_army_id_in_conn(&conn, tm.tournament_id, &p2)?;

        // Forfait en deux temps : soumis, puis confirmé par l'adversaire / un admin.
        // Réécrire player1/player2 explicitement : la vue lit les noms depuis
        // `matches`, et un UPDATE partiel + save du classement pouvait les perdre.
        conn.execute(
            "
            UPDATE tournament_matches SET
                player1 = ?1, player2 = ?2,
                player1_objectives = 0, player2_objectives = 0,
                player1_survivors = 0, player2_survivors = 0,
                player1_tournament_points = ?3, player2_tournament_points = ?4,
                outcome = ?5, is_forfeit = 1, is_unplayed = 0, forfeit_player = ?6,
                player1_elo_delta = 0, player2_elo_delta = 0,
                status = ?7, submitted_by_user_id = ?8, submitted_at = ?9,
                confirmed_by_user_id = NULL, confirmed_at = NULL,
                player1_army_id = ?10, player2_army_id = ?11,
                played_at = ?9
            WHERE id = ?12
            ",
            params![
                &p1,
                &p2,
                if normalize_name(&p1) == normalize_name(&winner) {
                    5
                } else {
                    0
                },
                if normalize_name(&p2) == normalize_name(&winner) {
                    5
                } else {
                    0
                },
                if normalize_name(&p1) == normalize_name(&winner) {
                    "player1_win"
                } else {
                    "player2_win"
                },
                &loser,
                TournamentMatchStatus::Submitted.as_str(),
                user_id,
                now,
                player1_army_id,
                player2_army_id,
                match_id,
            ],
        )?;
        drop(conn);

        let updated = self.get_match(match_id)?.context("match introuvable")?;
        if updated.player1.as_deref() != Some(p1.as_str())
            || updated.player2.as_deref() != Some(p2.as_str())
        {
            bail!(
                "forfait enregistré mais les joueurs ont été perdus — annulez puis réessayez après redémarrage"
            );
        }
        Ok(updated)
    }

    /// Annule un forfait (soumis ou confirmé) et remet le match jouable. Admin only.
    pub fn cancel_forfeit(&self, match_id: i64, is_admin: bool) -> Result<TournamentMatch> {
        if !is_admin {
            bail!("seul un admin peut annuler un forfait");
        }

        let conn = self.conn.lock().unwrap();
        let tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;
        if !tm.is_forfeit {
            bail!("ce match n'est pas un forfait");
        }

        let p1 = tm.player1.clone().context("joueur 1 manquant")?;
        let p2 = tm.player2.clone().context("joueur 2 manquant")?;
        conn.execute(
            "
            UPDATE tournament_matches SET
                player1 = ?1, player2 = ?2,
                player1_objectives = 0, player2_objectives = 0,
                player1_survivors = 0, player2_survivors = 0,
                player1_tournament_points = 0, player2_tournament_points = 0,
                outcome = '', is_forfeit = 0, forfeit_player = NULL,
                player1_elo_delta = 0, player2_elo_delta = 0,
                player1_rating_used = NULL, player2_rating_used = NULL,
                elo_applied_at = NULL,
                status = ?3, submitted_by_user_id = NULL, submitted_at = NULL,
                confirmed_by_user_id = NULL, confirmed_at = NULL,
                played_at = NULL
            WHERE id = ?4
            ",
            params![&p1, &p2, TournamentMatchStatus::Scheduled.as_str(), match_id],
        )?;
        // La ligne liée porte les joueurs. Un forfait a pu la clôturer :
        // on la remet jouable, sans effacer les noms.
        conn.execute(
            "
            UPDATE matches SET
                player1 = ?1,
                player2 = ?2,
                status = 'to_be_played',
                outcome = '',
                player1_objectives = 0,
                player2_objectives = 0,
                player1_survivors = 0,
                player2_survivors = 0
            WHERE id = (
                SELECT match_id FROM tournament_match_rows WHERE id = ?3
            )
              AND COALESCE(counts_for_elo, 0) = 0
            ",
            params![&p1, &p2, match_id],
        )?;
        drop(conn);

        // Si le forfait était confirmé en arbre, reconstruire la progression.
        if tm.status == TournamentMatchStatus::Confirmed && tm.phase != TournamentPhase::Pool {
            let conn = self.conn.lock().unwrap();
            self.rebuild_bracket_progression(&conn, tm.tournament_id)?;
        }
        if tm.status == TournamentMatchStatus::Confirmed && tm.phase == TournamentPhase::Pool {
            self.recompute_tournament_standings(tm.tournament_id, 32.0)?;
        }

        self.get_match(match_id)?.context("match introuvable")
    }

    /// Remet un match non joué au statut « à jouer » pour une saisie après coup.
    pub fn reopen_unplayed(&self, match_id: i64) -> Result<TournamentMatch> {
        let conn = self.conn.lock().unwrap();
        let tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;
        if !tm.is_unplayed {
            return Ok(tm);
        }

        conn.execute(
            "
            UPDATE tournament_matches SET
                player1_objectives = 0, player2_objectives = 0,
                player1_survivors = 0, player2_survivors = 0,
                player1_tournament_points = 0, player2_tournament_points = 0,
                outcome = '', is_forfeit = 0, is_unplayed = 0, forfeit_player = NULL,
                player1_elo_delta = 0, player2_elo_delta = 0,
                player1_rating_used = NULL, player2_rating_used = NULL,
                elo_applied_at = NULL,
                status = ?1,
                submitted_by_user_id = NULL, submitted_at = NULL,
                confirmed_by_user_id = NULL, confirmed_at = NULL,
                played_at = NULL
            WHERE id = ?2
            ",
            params![TournamentMatchStatus::Scheduled.as_str(), match_id],
        )?;
        drop(conn);
        self.get_match(match_id)?.context("match introuvable")
    }

    pub fn declare_match_unplayed(
        &self,
        match_id: i64,
        user_id: i64,
        is_admin: bool,
    ) -> Result<TournamentMatch> {
        if !is_admin {
            bail!("seul un admin peut déclarer un match non joué");
        }

        let conn = self.conn.lock().unwrap();
        let tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;

        if tm.phase != TournamentPhase::Pool {
            bail!("option réservée aux matchs de poule");
        }

        if tm.status == TournamentMatchStatus::Confirmed {
            bail!("ce match est déjà confirmé");
        }

        let p1 = tm.player1.clone().context("joueur 1 manquant")?;
        let p2 = tm.player2.clone().context("joueur 2 manquant")?;
        let now = now_unix();
        let player1_army_id = registration_army_id_in_conn(&conn, tm.tournament_id, &p1)?;
        let player2_army_id = registration_army_id_in_conn(&conn, tm.tournament_id, &p2)?;

        conn.execute(
            "
            UPDATE tournament_matches SET
                player1_objectives = 0, player2_objectives = 0,
                player1_survivors = 0, player2_survivors = 0,
                player1_tournament_points = 0, player2_tournament_points = 0,
                outcome = '', is_forfeit = 0, is_unplayed = 1, forfeit_player = NULL,
                player1_elo_delta = 0, player2_elo_delta = 0,
                status = ?1, confirmed_by_user_id = ?2, confirmed_at = ?3,
                player1_army_id = ?4, player2_army_id = ?5,
                played_at = ?3
            WHERE id = ?6
            ",
            params![
                TournamentMatchStatus::Confirmed.as_str(),
                user_id,
                now,
                player1_army_id,
                player2_army_id,
                match_id,
            ],
        )?;
        drop(conn);

        self.apply_confirmed_match(match_id, 32.0)?;
        self.get_match(match_id)?.context("match introuvable")
    }

    pub fn correct_match_score(
        &self,
        match_id: i64,
        request: &SubmitMatchRequest,
        k_factor: f64,
        actor: Option<&MatchActor>,
    ) -> Result<(TournamentMatch, bool)> {
        if request.player1_objectives > 10 || request.player2_objectives > 10 {
            bail!("objectifs invalides");
        }

        let conn = self.conn.lock().unwrap();
        let old = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;

        if let Some(actor) = actor {
            if !actor.is_admin {
                if old.status != TournamentMatchStatus::Submitted {
                    bail!("seuls les matchs en attente de confirmation peuvent être corrigés");
                }
                if old.is_forfeit || old.is_unplayed {
                    bail!("ce résultat ne peut pas être corrigé");
                }
                let player_name = actor
                    .player_name
                    .as_deref()
                    .context("compte joueur requis")?;
                if !player_is_in_match(&old, player_name) {
                    bail!("seul un participant ou un admin peut corriger");
                }
            }
        }

        if old.status != TournamentMatchStatus::Confirmed
            && old.status != TournamentMatchStatus::Submitted
        {
            bail!("seuls les matchs soumis ou confirmés peuvent être corrigés");
        }

        let p1 = old.player1.as_ref().context("joueur 1 manquant")?;
        let p2 = old.player2.as_ref().context("joueur 2 manquant")?;

        let list_update = match (request.player1_list_slot, request.player2_list_slot) {
            (Some(slot1), Some(slot2)) => {
                let reg1 = self
                    .registration_for_player_in_conn(&conn, old.tournament_id, &normalize_name(p1))?
                    .context("inscription du joueur 1 introuvable")?;
                let reg2 = self
                    .registration_for_player_in_conn(&conn, old.tournament_id, &normalize_name(p2))?
                    .context("inscription du joueur 2 introuvable")?;
                let use_final_lists = match_uses_final_phase_lists_in_conn(&conn, &old)?;
                if use_final_lists {
                    require_final_phase_lists(&reg1, &reg2)?;
                }
                let code1 = registration_list_for_slot(&reg1, use_final_lists, slot1)?;
                let code2 = registration_list_for_slot(&reg2, use_final_lists, slot2)?;
                let id1 = get_or_create_in_conn(&conn, &code1)?.id;
                let id2 = get_or_create_in_conn(&conn, &code2)?.id;
                Some((code1, code2, id1, id2))
            }
            (None, None) => None,
            _ => bail!("choisissez la liste de chaque joueur (1 ou 2)"),
        };

        // Match encore en attente : le score est mis à jour, les classements
        // et l'arbre restent appliqués seulement à la confirmation.
        if old.status == TournamentMatchStatus::Submitted {
            let outcome =
                outcome_from_objectives(request.player1_objectives, request.player2_objectives);
            if let Some((code1, code2, id1, id2)) = list_update {
                conn.execute(
                    "
                    UPDATE tournament_matches SET
                        player1_objectives = ?1, player2_objectives = ?2,
                        player1_survivors = ?3, player2_survivors = ?4,
                        outcome = ?5,
                        is_forfeit = 0, is_unplayed = 0, forfeit_player = NULL,
                        player1_army_list_code = ?6, player2_army_list_code = ?7,
                        player1_army_list_id = ?8, player2_army_list_id = ?9
                    WHERE id = ?10
                    ",
                    params![
                        request.player1_objectives,
                        request.player2_objectives,
                        request.player1_survivors,
                        request.player2_survivors,
                        outcome_to_str(outcome),
                        code1,
                        code2,
                        id1,
                        id2,
                        match_id,
                    ],
                )?;
            } else {
                conn.execute(
                    "
                    UPDATE tournament_matches SET
                        player1_objectives = ?1, player2_objectives = ?2,
                        player1_survivors = ?3, player2_survivors = ?4,
                        outcome = ?5,
                        is_forfeit = 0, is_unplayed = 0, forfeit_player = NULL
                    WHERE id = ?6
                    ",
                    params![
                        request.player1_objectives,
                        request.player2_objectives,
                        request.player1_survivors,
                        request.player2_survivors,
                        outcome_to_str(outcome),
                        match_id,
                    ],
                )?;
            }

            let tp1 = tournament_points_for_player(
                outcome,
                true,
                request.player1_objectives,
                request.player2_objectives,
                false,
            );
            let tp2 = tournament_points_for_player(
                outcome,
                false,
                request.player1_objectives,
                request.player2_objectives,
                false,
            );
            let (rating1, rating2) = self.ratings_for_match_in_conn(&conn, &old, k_factor)?;
            let (delta1, delta2) = compute_elo_deltas(rating1, rating2, outcome, k_factor);
            let now = now_unix();
            let new_submitter = actor.and_then(|actor| {
                if submission_should_move(actor, &old) {
                    Some(actor.user_id)
                } else {
                    None
                }
            });
            conn.execute(
                "
                UPDATE tournament_matches SET
                    player1_tournament_points = ?1, player2_tournament_points = ?2,
                    player1_elo_delta = ?3, player2_elo_delta = ?4,
                    player1_rating_used = ?5, player2_rating_used = ?6,
                    submitted_by_user_id = COALESCE(?7, submitted_by_user_id),
                    submitted_at = CASE WHEN ?7 IS NOT NULL THEN ?8 ELSE submitted_at END
                WHERE id = ?9
                ",
                params![
                    tp1,
                    tp2,
                    delta1,
                    delta2,
                    rating1,
                    rating2,
                    new_submitter,
                    now,
                    match_id,
                ],
            )?;
            drop(conn);
            let updated = self.get_match(match_id)?.context("match introuvable")?;
            return Ok((updated, false));
        }

        let old_winner = if old.is_unplayed {
            None
        } else {
            bracket_match_winner(&old)
        };
        let new_winner = bracket_winner_from_scores(
            p1,
            p2,
            request.player1_objectives,
            request.player2_objectives,
            request.player1_survivors,
            request.player2_survivors,
        )?;
        let winner_changed = old.phase != TournamentPhase::Pool
            && old_winner.as_ref().map(|name| normalize_name(name))
                != Some(normalize_name(&new_winner));

        if winner_changed {
            if self.bracket_downstream_confirmed(&conn, &old)? {
                bail!("impossible de changer le vainqueur : la phase suivante est déjà jouée");
            }
        }

        if let Some((code1, code2, id1, id2)) = list_update {
            conn.execute(
                "
                UPDATE tournament_matches SET
                    player1_objectives = ?1, player2_objectives = ?2,
                    player1_survivors = ?3, player2_survivors = ?4,
                    is_forfeit = 0, is_unplayed = 0, forfeit_player = NULL,
                    player1_army_list_code = ?5, player2_army_list_code = ?6,
                    player1_army_list_id = ?7, player2_army_list_id = ?8
                WHERE id = ?9
                ",
                params![
                    request.player1_objectives,
                    request.player2_objectives,
                    request.player1_survivors,
                    request.player2_survivors,
                    code1,
                    code2,
                    id1,
                    id2,
                    match_id,
                ],
            )?;
        } else {
            conn.execute(
                "
                UPDATE tournament_matches SET
                    player1_objectives = ?1, player2_objectives = ?2,
                    player1_survivors = ?3, player2_survivors = ?4,
                    is_forfeit = 0, is_unplayed = 0, forfeit_player = NULL
                WHERE id = ?5
                ",
                params![
                    request.player1_objectives,
                    request.player2_objectives,
                    request.player1_survivors,
                    request.player2_survivors,
                    match_id,
                ],
            )?;
        }

        let tournament_id = old.tournament_id;
        if winner_changed {
            self.clear_downstream_bracket(&conn, tournament_id, &old)?;
        }
        drop(conn);

        self.recompute_tournament_standings(tournament_id, k_factor)?;

        if winner_changed {
            let conn = self.conn.lock().unwrap();
            self.rebuild_bracket_progression(&conn, tournament_id)?;
        }

        let updated = self.get_match(match_id)?.context("match introuvable")?;
        Ok((updated, winner_changed))
    }

    pub fn bracket_elo_snapshot(
        &self,
        tournament_id: i64,
    ) -> Result<HashMap<i64, (f64, f64, String, String)>> {
        let conn = self.conn.lock().unwrap();
        Ok(self
            .list_matches_in_conn(&conn, tournament_id)?
            .into_iter()
            .filter(|m| {
                m.status == TournamentMatchStatus::Confirmed
                    && m.phase != TournamentPhase::Pool
                    && !m.is_forfeit
            })
            .map(|m| {
                (
                    m.id,
                    (
                        m.player1_elo_delta,
                        m.player2_elo_delta,
                        m.player1.clone().unwrap_or_default(),
                        m.player2.clone().unwrap_or_default(),
                    ),
                )
            })
            .collect())
    }

    fn recompute_tournament_standings(&self, tournament_id: i64, k_factor: f64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        conn.execute(
            "
            UPDATE tournament_players SET
                pool_points = 0, pool_objectives = 0, pool_survivors = 0, pool_elo_delta = 0
            WHERE tournament_id = ?1
            ",
            params![tournament_id],
        )?;

        let mut matches: Vec<TournamentMatch> = self
            .list_matches_in_conn(&conn, tournament_id)?
            .into_iter()
            .filter(|m| m.status == TournamentMatchStatus::Confirmed)
            .collect();
        matches.sort_by(compare_matches_for_recompute);

        for tm in &matches {
            if tm.is_unplayed {
                continue;
            }

            if tm.is_forfeit {
                self.update_pool_standings_in_conn(&conn, tm)?;
                continue;
            }

            let outcome = outcome_from_objectives(tm.player1_objectives, tm.player2_objectives);
            let tp1 = tournament_points_for_player(
                outcome,
                true,
                tm.player1_objectives,
                tm.player2_objectives,
                false,
            );
            let tp2 = tournament_points_for_player(
                outcome,
                false,
                tm.player1_objectives,
                tm.player2_objectives,
                false,
            );

            if tm.phase == TournamentPhase::Pool {
                let (rating1, rating2) = self.ratings_for_match_in_conn(&conn, tm, k_factor)?;
                let (delta1, delta2) = compute_elo_deltas(rating1, rating2, outcome, k_factor);
                conn.execute(
                    "
                    UPDATE tournament_matches SET
                        player1_tournament_points = ?1, player2_tournament_points = ?2,
                        outcome = ?3,
                        player1_elo_delta = ?4, player2_elo_delta = ?5,
                        player1_rating_used = ?6, player2_rating_used = ?7
                    WHERE id = ?8
                    ",
                    params![
                        tp1,
                        tp2,
                        outcome_to_str(outcome),
                        delta1,
                        delta2,
                        rating1,
                        rating2,
                        tm.id,
                    ],
                )?;

                let p1_key = normalize_name(tm.player1.as_ref().unwrap());
                let p2_key = normalize_name(tm.player2.as_ref().unwrap());
                conn.execute(
                    "
                    UPDATE tournament_players SET pool_elo_delta = pool_elo_delta + ?1
                    WHERE tournament_id = ?2 AND player_name_key = ?3
                    ",
                    params![delta1, tournament_id, p1_key],
                )?;
                conn.execute(
                    "
                    UPDATE tournament_players SET pool_elo_delta = pool_elo_delta + ?2
                    WHERE tournament_id = ?1 AND player_name_key = ?3
                    ",
                    params![tournament_id, delta2, p2_key],
                )?;
            } else {
                conn.execute(
                    "
                    UPDATE tournament_matches SET
                        player1_tournament_points = ?1, player2_tournament_points = ?2,
                        outcome = ?3
                    WHERE id = ?4
                    ",
                    params![tp1, tp2, outcome_to_str(outcome), tm.id],
                )?;
            }

            let refreshed = self
                .get_match_in_conn(&conn, tm.id)?
                .context("match introuvable")?;
            self.update_pool_standings_in_conn(&conn, &refreshed)?;
        }

        if tournament.pools_finalized_at.is_some() {
            conn.execute(
                "
                UPDATE tournament_players SET
                    bracket_rating = start_rating + pool_elo_delta
                WHERE tournament_id = ?1
                ",
                params![tournament_id],
            )?;

            let bracket_matches: Vec<TournamentMatch> = matches
                .into_iter()
                .filter(|m| m.phase != TournamentPhase::Pool && !m.is_forfeit)
                .collect();

            for tm in bracket_matches {
                let (rating1, rating2) = self.ratings_for_match_in_conn(&conn, &tm, k_factor)?;
                let outcome = outcome_from_objectives(tm.player1_objectives, tm.player2_objectives);
                let (delta1, delta2) = compute_elo_deltas(rating1, rating2, outcome, k_factor);

                conn.execute(
                    "
                    UPDATE tournament_matches SET
                        player1_elo_delta = ?1, player2_elo_delta = ?2,
                        player1_rating_used = ?3, player2_rating_used = ?4,
                        outcome = ?5
                    WHERE id = ?6
                    ",
                    params![
                        delta1,
                        delta2,
                        rating1,
                        rating2,
                        outcome_to_str(outcome),
                        tm.id,
                    ],
                )?;

                let p1_key = normalize_name(tm.player1.as_ref().unwrap());
                let p2_key = normalize_name(tm.player2.as_ref().unwrap());
                conn.execute(
                    "
                    UPDATE tournament_players SET bracket_rating = bracket_rating + ?1
                    WHERE tournament_id = ?2 AND player_name_key = ?3
                    ",
                    params![delta1, tournament_id, p1_key],
                )?;
                conn.execute(
                    "
                    UPDATE tournament_players SET bracket_rating = bracket_rating + ?2
                    WHERE tournament_id = ?1 AND player_name_key = ?3
                    ",
                    params![tournament_id, delta2, p2_key],
                )?;
            }
        }

        Ok(())
    }

    fn bracket_downstream_confirmed(
        &self,
        conn: &Connection,
        tm: &TournamentMatch,
    ) -> Result<bool> {
        let Some(next_phase) = next_bracket_phase(tm.phase) else {
            return Ok(false);
        };
        let slot = tm.bracket_slot.unwrap_or(0);
        let next_slot = slot / 2;
        self.bracket_slot_confirmed(conn, tm.tournament_id, next_phase, next_slot)
    }

    fn bracket_slot_confirmed(
        &self,
        conn: &Connection,
        tournament_id: i64,
        phase: TournamentPhase,
        slot: u32,
    ) -> Result<bool> {
        let status: Option<String> = conn
            .query_row(
                "
            SELECT status FROM tournament_matches
            WHERE tournament_id = ?1 AND phase = ?2 AND bracket_slot = ?3
            ",
                params![tournament_id, phase.as_str(), slot],
                |row| row.get(0),
            )
            .optional()?;

        if status.as_deref() == Some(TournamentMatchStatus::Confirmed.as_str()) {
            return Ok(true);
        }

        let Some(next_phase) = next_bracket_phase(phase) else {
            return Ok(false);
        };
        self.bracket_slot_confirmed(conn, tournament_id, next_phase, slot / 2)
    }

    fn clear_downstream_bracket(
        &self,
        conn: &Connection,
        tournament_id: i64,
        tm: &TournamentMatch,
    ) -> Result<()> {
        self.clear_downstream_from(conn, tournament_id, tm.phase, tm.bracket_slot.unwrap_or(0))
    }

    fn clear_downstream_from(
        &self,
        conn: &Connection,
        tournament_id: i64,
        phase: TournamentPhase,
        slot: u32,
    ) -> Result<()> {
        let Some(next_phase) = next_bracket_phase(phase) else {
            return Ok(());
        };

        let next_slot = slot / 2;
        let is_player1 = slot % 2 == 0;
        let column = if is_player1 { "player1" } else { "player2" };

        conn.execute(
            &format!(
                "
                UPDATE tournament_matches SET {column} = NULL
                WHERE tournament_id = ?1 AND phase = ?2 AND bracket_slot = ?3
                  AND status != ?4
                "
            ),
            params![
                tournament_id,
                next_phase.as_str(),
                next_slot,
                TournamentMatchStatus::Confirmed.as_str(),
            ],
        )?;

        if phase == TournamentPhase::RoundOf16 {
            conn.execute(
                "
                UPDATE tournament_matches SET player2 = NULL
                WHERE tournament_id = ?1 AND phase = 'quarter' AND bracket_slot = ?2
                  AND status != ?3
                ",
                params![
                    tournament_id,
                    slot,
                    TournamentMatchStatus::Confirmed.as_str(),
                ],
            )?;
        }

        self.clear_downstream_from(conn, tournament_id, next_phase, next_slot)
    }

    fn rebuild_bracket_progression(&self, conn: &Connection, tournament_id: i64) -> Result<()> {
        let mut matches: Vec<TournamentMatch> = self
            .list_matches_in_conn(conn, tournament_id)?
            .into_iter()
            .filter(|m| {
                m.status == TournamentMatchStatus::Confirmed && m.phase != TournamentPhase::Pool
            })
            .collect();
        matches.sort_by(compare_matches_for_recompute);

        for tm in matches {
            let fresh = self
                .get_match_in_conn(conn, tm.id)?
                .context("match introuvable")?;
            self.advance_bracket_in_conn(conn, &fresh)?;
        }
        Ok(())
    }

    pub fn sync_bracket_progression(&self, tournament_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        self.rebuild_bracket_progression(&conn, tournament_id)
    }

    fn apply_confirmed_match(&self, match_id: i64, k_factor: f64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let tm = self
            .get_match_in_conn(&conn, match_id)?
            .context("match introuvable")?;

        if tm.status != TournamentMatchStatus::Confirmed {
            return Ok(());
        }

        if tm.is_unplayed {
            return Ok(());
        }

        // Un résultat de poule saisi après la clôture doit recalculer points et Elo d'arbre.
        if tm.phase == TournamentPhase::Pool {
            let pools_finalized = self
                .get_in_conn(&conn, tm.tournament_id)?
                .context("tournoi introuvable")?
                .pools_finalized_at
                .is_some();
            if pools_finalized {
                let tournament_id = tm.tournament_id;
                drop(conn);
                return self.recompute_tournament_standings(tournament_id, k_factor);
            }
        }

        if tm.is_forfeit {
            self.update_pool_standings_in_conn(&conn, &tm)?;
            if tm.phase != TournamentPhase::Pool {
                self.advance_bracket_in_conn(&conn, &tm)?;
            }
            return Ok(());
        }

        if tm.phase != TournamentPhase::Pool {
            bracket_match_winner(&tm).context(
                "match nul en arbre : les points de survivants doivent départager les joueurs",
            )?;
        }

        if tm.phase == TournamentPhase::Pool {
            self.update_pool_standings_in_conn(&conn, &tm)?;
            let p1_key = normalize_name(tm.player1.as_ref().unwrap());
            let p2_key = normalize_name(tm.player2.as_ref().unwrap());

            conn.execute(
                "
                UPDATE tournament_players SET pool_elo_delta = pool_elo_delta + ?1
                WHERE tournament_id = ?2 AND player_name_key = ?3
                ",
                params![tm.player1_elo_delta, tm.tournament_id, p1_key],
            )?;
            conn.execute(
                "
                UPDATE tournament_players SET pool_elo_delta = pool_elo_delta + ?2
                WHERE tournament_id = ?1 AND player_name_key = ?3
                ",
                params![tm.tournament_id, tm.player2_elo_delta, p2_key],
            )?;
            return Ok(());
        }

        self.update_pool_standings_in_conn(&conn, &tm)?;
        self.advance_bracket_in_conn(&conn, &tm)?;
        Ok(())
    }

    pub fn finalize_pools(&self, tournament_id: i64) -> Result<Tournament> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        if tournament.status != TournamentStatus::Started {
            bail!("tournoi non démarré");
        }
        if tournament.structure == TournamentStructure::Swiss {
            bail!("les rondes suisses n'ont pas de phase de poules à clôturer");
        }

        let unconfirmed: i64 = conn.query_row(
            "
            SELECT COUNT(*) FROM tournament_matches
            WHERE tournament_id = ?1 AND phase = 'pool' AND status != 'confirmed'
            ",
            params![tournament_id],
            |row| row.get(0),
        )?;
        if unconfirmed > 0 {
            bail!("{unconfirmed} match(s) de poule non confirmé(s)");
        }

        let snapshots = self.list_snapshots_in_conn(&conn, tournament_id)?;
        for snap in &snapshots {
            let bracket_rating = snap.start_rating + snap.pool_elo_delta;
            conn.execute(
                "
                UPDATE tournament_players SET bracket_rating = ?1
                WHERE tournament_id = ?2 AND player_name_key = ?3
                ",
                params![
                    bracket_rating,
                    tournament_id,
                    normalize_name(&snap.player_name),
                ],
            )?;
        }

        if tournament.structure == TournamentStructure::PoolsFinal {
            self.create_final_pool_in_conn(&conn, tournament_id, &tournament)?;
        }

        let now = now_unix();
        conn.execute(
            "
            UPDATE tournaments SET pools_finalized_at = ?1 WHERE id = ?2
            ",
            params![now, tournament_id],
        )?;

        drop(conn);
        self.get(tournament_id)?.context("tournoi introuvable")
    }

    pub fn setup_bracket(
        &self,
        tournament_id: i64,
        request: &SetupBracketRequest,
    ) -> Result<Vec<TournamentMatch>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;

        if tournament.status != TournamentStatus::Started {
            bail!("tournoi non démarré");
        }
        if !tournament.structure.uses_bracket() {
            bail!("ce format n'utilise pas d'arbre");
        }
        if tournament.pools_finalized_at.is_none() {
            bail!("clôturez d'abord les poules");
        }

        let confirmed: i64 = conn.query_row(
            "
            SELECT COUNT(*) FROM tournament_matches
            WHERE tournament_id = ?1 AND phase != 'pool' AND status = 'confirmed'
            ",
            params![tournament_id],
            |row| row.get(0),
        )?;
        if confirmed > 0 {
            bail!("impossible de modifier l'arbre après des matchs confirmés");
        }

        let expected_count = match tournament.bracket_format {
            BracketFormat::QuartersDirect | BracketFormat::RoundOf16 => 4,
            BracketFormat::RoundOf16Full => 8,
        };

        if request.matches.len() != expected_count {
            bail!("{expected_count} match(s) requis pour ce format");
        }

        let mut slots: Vec<u32> = request.matches.iter().map(|m| m.bracket_slot).collect();
        slots.sort_unstable();
        slots.dedup();
        if slots.len() != expected_count {
            bail!("slots dupliqués ou invalides");
        }
        for (index, slot) in slots.iter().enumerate() {
            if *slot != index as u32 {
                bail!("slots dupliqués ou invalides");
            }
        }

        let qualified = self.qualified_players_in_conn(&conn, tournament_id)?;
        let mut used = std::collections::HashSet::new();
        for setup in &request.matches {
            for player in [&setup.player1, &setup.player2] {
                let key = normalize_name(player);
                if !qualified.contains(&key) {
                    bail!("joueur non qualifié: {player}");
                }
                if !used.insert(key) {
                    bail!("joueur utilisé plusieurs fois: {player}");
                }
            }

            if matches!(tournament.bracket_format, BracketFormat::RoundOf16) {
                let first = setup
                    .quarter_player1
                    .as_ref()
                    .context("1er de poule requis pour les quarts")?;
                let key = normalize_name(first);
                if !qualified.contains(&key) {
                    bail!("joueur non qualifié: {first}");
                }
                if !used.insert(key) {
                    bail!("joueur utilisé plusieurs fois: {first}");
                }
            }
        }

        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM tournament_matches WHERE tournament_id = ?1 AND phase != 'pool'",
            params![tournament_id],
        )?;

        match tournament.bracket_format {
            BracketFormat::QuartersDirect => {
                for setup in &request.matches {
                    tx.execute(
                        "
                        INSERT INTO tournament_matches
                            (tournament_id, phase, bracket_slot, player1, player2, status)
                        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                        ",
                        params![
                            tournament_id,
                            TournamentPhase::Quarter.as_str(),
                            setup.bracket_slot,
                            setup.player1,
                            setup.player2,
                            TournamentMatchStatus::Scheduled.as_str(),
                        ],
                    )?;
                }
                for slot in 0..2 {
                    tx.execute(
                        "
                        INSERT INTO tournament_matches
                            (tournament_id, phase, bracket_slot, status)
                        VALUES (?1, ?2, ?3, ?4)
                        ",
                        params![
                            tournament_id,
                            TournamentPhase::Semi.as_str(),
                            slot,
                            TournamentMatchStatus::Scheduled.as_str(),
                        ],
                    )?;
                }
                tx.execute(
                    "
                    INSERT INTO tournament_matches
                        (tournament_id, phase, bracket_slot, status)
                    VALUES (?1, ?2, 0, ?3)
                    ",
                    params![
                        tournament_id,
                        TournamentPhase::Final.as_str(),
                        TournamentMatchStatus::Scheduled.as_str(),
                    ],
                )?;
            }
            BracketFormat::RoundOf16 => {
                for setup in &request.matches {
                    tx.execute(
                        "
                        INSERT INTO tournament_matches
                            (tournament_id, phase, bracket_slot, player1, player2, status)
                        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                        ",
                        params![
                            tournament_id,
                            TournamentPhase::RoundOf16.as_str(),
                            setup.bracket_slot,
                            setup.player1,
                            setup.player2,
                            TournamentMatchStatus::Scheduled.as_str(),
                        ],
                    )?;
                    tx.execute(
                        "
                        INSERT INTO tournament_matches
                            (tournament_id, phase, bracket_slot, player1, status)
                        VALUES (?1, ?2, ?3, ?4, ?5)
                        ",
                        params![
                            tournament_id,
                            TournamentPhase::Quarter.as_str(),
                            setup.bracket_slot,
                            setup.quarter_player1,
                            TournamentMatchStatus::Scheduled.as_str(),
                        ],
                    )?;
                }
                for slot in 0..2 {
                    tx.execute(
                        "
                        INSERT INTO tournament_matches
                            (tournament_id, phase, bracket_slot, status)
                        VALUES (?1, ?2, ?3, ?4)
                        ",
                        params![
                            tournament_id,
                            TournamentPhase::Semi.as_str(),
                            slot,
                            TournamentMatchStatus::Scheduled.as_str(),
                        ],
                    )?;
                }
                tx.execute(
                    "
                    INSERT INTO tournament_matches
                        (tournament_id, phase, bracket_slot, status)
                    VALUES (?1, ?2, 0, ?3)
                    ",
                    params![
                        tournament_id,
                        TournamentPhase::Final.as_str(),
                        TournamentMatchStatus::Scheduled.as_str(),
                    ],
                )?;
            }
            BracketFormat::RoundOf16Full => {
                for setup in &request.matches {
                    tx.execute(
                        "
                        INSERT INTO tournament_matches
                            (tournament_id, phase, bracket_slot, player1, player2, status)
                        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                        ",
                        params![
                            tournament_id,
                            TournamentPhase::RoundOf16.as_str(),
                            setup.bracket_slot,
                            setup.player1,
                            setup.player2,
                            TournamentMatchStatus::Scheduled.as_str(),
                        ],
                    )?;
                }
                for slot in 0..4 {
                    tx.execute(
                        "
                        INSERT INTO tournament_matches
                            (tournament_id, phase, bracket_slot, status)
                        VALUES (?1, ?2, ?3, ?4)
                        ",
                        params![
                            tournament_id,
                            TournamentPhase::Quarter.as_str(),
                            slot,
                            TournamentMatchStatus::Scheduled.as_str(),
                        ],
                    )?;
                }
                for slot in 0..2 {
                    tx.execute(
                        "
                        INSERT INTO tournament_matches
                            (tournament_id, phase, bracket_slot, status)
                        VALUES (?1, ?2, ?3, ?4)
                        ",
                        params![
                            tournament_id,
                            TournamentPhase::Semi.as_str(),
                            slot,
                            TournamentMatchStatus::Scheduled.as_str(),
                        ],
                    )?;
                }
                tx.execute(
                    "
                    INSERT INTO tournament_matches
                        (tournament_id, phase, bracket_slot, status)
                    VALUES (?1, ?2, 0, ?3)
                    ",
                    params![
                        tournament_id,
                        TournamentPhase::Final.as_str(),
                        TournamentMatchStatus::Scheduled.as_str(),
                    ],
                )?;
            }
        }

        tx.commit()?;
        drop(conn);
        // Assigne les scénarios d'arbre s'ils sont déjà choisis ; sinon l'orga pourra le faire après.
        let _ = self.assign_bracket_scenarios(tournament_id);
        let conn = self.conn.lock().unwrap();
        self.list_matches_in_conn(&conn, tournament_id)
    }

    pub fn generate_bracket(&self, tournament_id: i64) -> Result<Vec<TournamentMatch>> {
        let conn = self.conn.lock().unwrap();
        let tournament = self
            .get_in_conn(&conn, tournament_id)?
            .context("tournoi introuvable")?;
        if !tournament.structure.uses_bracket() {
            bail!("ce format n'utilise pas d'arbre");
        }

        let pools = self.list_pools_in_conn(&conn, tournament_id)?;
        let pool_standings: Vec<(i64, Vec<PoolPlayer>)> = pools
            .iter()
            .filter(|pool| is_group_pool(&tournament, pool))
            .map(|pool| {
                let mut sorted = pool.players.clone();
                sorted.sort_by(|a, b| {
                    b.points
                        .cmp(&a.points)
                        .then_with(|| b.objectives.cmp(&a.objectives))
                        .then_with(|| b.survivors.cmp(&a.survivors))
                });
                (pool.id, sorted)
            })
            .collect();

        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM tournament_matches WHERE tournament_id = ?1 AND phase != 'pool'",
            params![tournament_id],
        )?;

        match tournament.bracket_format {
            BracketFormat::QuartersDirect => {
                self.insert_quarters_direct(&tx, tournament_id, &pool_standings)?;
            }
            BracketFormat::RoundOf16 => {
                self.insert_round_of_16_with_byes(&tx, tournament_id, &pool_standings)?;
            }
            BracketFormat::RoundOf16Full => {
                self.insert_round_of_16_full(&tx, tournament_id, &pool_standings)?;
            }
        }

        tx.commit()?;
        drop(conn);
        let _ = self.assign_bracket_scenarios(tournament_id);
        let conn = self.conn.lock().unwrap();
        self.list_matches_in_conn(&conn, tournament_id)
    }

    fn insert_quarters_direct(
        &self,
        tx: &Transaction,
        tournament_id: i64,
        standings: &[(i64, Vec<PoolPlayer>)],
    ) -> Result<()> {
        if standings.len() != 4 {
            bail!("4 poules requises");
        }
        let mut firsts = Vec::new();
        let mut seconds = Vec::new();
        for (_, players) in standings {
            let first = players.first().context("poule vide")?;
            let second = players.get(1).context("pas assez de joueurs en poule")?;
            firsts.push(first.player_name.clone());
            seconds.push(second.player_name.clone());
        }

        let qf_pairs = [
            (&firsts[0], &seconds[1]),
            (&firsts[1], &seconds[0]),
            (&firsts[2], &seconds[3]),
            (&firsts[3], &seconds[2]),
        ];

        for (slot, (p1, p2)) in qf_pairs.iter().enumerate() {
            tx.execute(
                "
                INSERT INTO tournament_matches
                    (tournament_id, phase, bracket_slot, player1, player2, status)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ",
                params![
                    tournament_id,
                    TournamentPhase::Quarter.as_str(),
                    slot as u32,
                    p1,
                    p2,
                    TournamentMatchStatus::Scheduled.as_str(),
                ],
            )?;
        }

        for slot in 0..2 {
            tx.execute(
                "
                INSERT INTO tournament_matches
                    (tournament_id, phase, bracket_slot, status)
                VALUES (?1, ?2, ?3, ?4)
                ",
                params![
                    tournament_id,
                    TournamentPhase::Semi.as_str(),
                    slot,
                    TournamentMatchStatus::Scheduled.as_str(),
                ],
            )?;
        }

        tx.execute(
            "
            INSERT INTO tournament_matches
                (tournament_id, phase, bracket_slot, status)
            VALUES (?1, ?2, 0, ?3)
            ",
            params![
                tournament_id,
                TournamentPhase::Final.as_str(),
                TournamentMatchStatus::Scheduled.as_str(),
            ],
        )?;
        Ok(())
    }

    fn insert_round_of_16_with_byes(
        &self,
        tx: &Transaction,
        tournament_id: i64,
        standings: &[(i64, Vec<PoolPlayer>)],
    ) -> Result<()> {
        if standings.len() != 4 {
            bail!("4 poules requises");
        }

        let ranked: Vec<Vec<PoolPlayer>> = standings
            .iter()
            .map(|(_, players)| {
                let mut sorted = players.clone();
                sort_pool_standings(&mut sorted);
                sorted
            })
            .collect();

        let barrages = round_of_16_barrage_pairings(&ranked)
            .context("impossible de générer les barrages (2e ou 3e manquant)")?;

        for barrage in &barrages {
            tx.execute(
                "
                INSERT INTO tournament_matches
                    (tournament_id, phase, bracket_slot, player1, player2, status)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ",
                params![
                    tournament_id,
                    TournamentPhase::RoundOf16.as_str(),
                    barrage.bracket_slot,
                    barrage.player1,
                    barrage.player2,
                    TournamentMatchStatus::Scheduled.as_str(),
                ],
            )?;
            tx.execute(
                "
                INSERT INTO tournament_matches
                    (tournament_id, phase, bracket_slot, player1, status)
                VALUES (?1, ?2, ?3, ?4, ?5)
                ",
                params![
                    tournament_id,
                    TournamentPhase::Quarter.as_str(),
                    barrage.bracket_slot,
                    barrage.quarter_player1,
                    TournamentMatchStatus::Scheduled.as_str(),
                ],
            )?;
        }

        for slot in 0..2 {
            tx.execute(
                "
                INSERT INTO tournament_matches
                    (tournament_id, phase, bracket_slot, status)
                VALUES (?1, ?2, ?3, ?4)
                ",
                params![
                    tournament_id,
                    TournamentPhase::Semi.as_str(),
                    slot,
                    TournamentMatchStatus::Scheduled.as_str(),
                ],
            )?;
        }

        tx.execute(
            "
            INSERT INTO tournament_matches
                (tournament_id, phase, bracket_slot, status)
            VALUES (?1, ?2, 0, ?3)
            ",
            params![
                tournament_id,
                TournamentPhase::Final.as_str(),
                TournamentMatchStatus::Scheduled.as_str(),
            ],
        )?;
        Ok(())
    }

    fn insert_round_of_16_full(
        &self,
        tx: &Transaction,
        tournament_id: i64,
        standings: &[(i64, Vec<PoolPlayer>)],
    ) -> Result<()> {
        if standings.len() != 8 {
            bail!("8 poules requises");
        }

        let mut firsts = Vec::new();
        let mut seconds = Vec::new();
        for (_, players) in standings {
            firsts.push(players.first().context("poule vide")?.player_name.clone());
            seconds.push(players.get(1).context("2e manquant")?.player_name.clone());
        }

        let pairs = [
            (&firsts[0], &seconds[1]),
            (&firsts[1], &seconds[0]),
            (&firsts[2], &seconds[3]),
            (&firsts[3], &seconds[2]),
            (&firsts[4], &seconds[5]),
            (&firsts[5], &seconds[4]),
            (&firsts[6], &seconds[7]),
            (&firsts[7], &seconds[6]),
        ];

        for (slot, (p1, p2)) in pairs.iter().enumerate() {
            tx.execute(
                "
                INSERT INTO tournament_matches
                    (tournament_id, phase, bracket_slot, player1, player2, status)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ",
                params![
                    tournament_id,
                    TournamentPhase::RoundOf16.as_str(),
                    slot as u32,
                    p1,
                    p2,
                    TournamentMatchStatus::Scheduled.as_str(),
                ],
            )?;
        }

        for slot in 0..4 {
            tx.execute(
                "
                INSERT INTO tournament_matches
                    (tournament_id, phase, bracket_slot, status)
                VALUES (?1, ?2, ?3, ?4)
                ",
                params![
                    tournament_id,
                    TournamentPhase::Quarter.as_str(),
                    slot,
                    TournamentMatchStatus::Scheduled.as_str(),
                ],
            )?;
        }

        for slot in 0..2 {
            tx.execute(
                "
                INSERT INTO tournament_matches
                    (tournament_id, phase, bracket_slot, status)
                VALUES (?1, ?2, ?3, ?4)
                ",
                params![
                    tournament_id,
                    TournamentPhase::Semi.as_str(),
                    slot,
                    TournamentMatchStatus::Scheduled.as_str(),
                ],
            )?;
        }

        tx.execute(
            "
            INSERT INTO tournament_matches
                (tournament_id, phase, bracket_slot, status)
            VALUES (?1, ?2, 0, ?3)
            ",
            params![
                tournament_id,
                TournamentPhase::Final.as_str(),
                TournamentMatchStatus::Scheduled.as_str(),
            ],
        )?;
        Ok(())
    }

    fn advance_bracket_in_conn(&self, conn: &Connection, tm: &TournamentMatch) -> Result<()> {
        let winner = bracket_match_winner(tm).context(
            "impossible de déterminer le vainqueur (égalité aux points de survivants sur un nul)",
        )?;

        if tm.phase == TournamentPhase::RoundOf16
            && matches!(
                self.get_in_conn(conn, tm.tournament_id)?
                    .unwrap()
                    .bracket_format,
                BracketFormat::RoundOf16
            )
        {
            // Barrage : le 1er de poule est déjà en player1 du quart, le vainqueur va en player2.
            self.fill_quarters_after_r16(conn, tm)?;
            return Ok(());
        }

        let next = next_bracket_phase(tm.phase);
        let Some(next_phase) = next else {
            self.complete_tournament_in_conn(conn, tm.tournament_id, &winner)?;
            return Ok(());
        };

        let next_slot = tm.bracket_slot.unwrap_or(0) / 2;
        let is_player1 = tm.bracket_slot.unwrap_or(0) % 2 == 0;

        let mut stmt = conn.prepare(
            "
            SELECT id, player1, player2 FROM tournament_matches
            WHERE tournament_id = ?1 AND phase = ?2 AND bracket_slot = ?3
            ",
        )?;
        let mut rows = stmt.query(params![tm.tournament_id, next_phase.as_str(), next_slot,])?;

        if let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if is_player1 {
                conn.execute(
                    "UPDATE tournament_matches SET player1 = ?1 WHERE id = ?2",
                    params![winner, id],
                )?;
            } else {
                conn.execute(
                    "UPDATE tournament_matches SET player2 = ?1 WHERE id = ?2",
                    params![winner, id],
                )?;
            }
        }

        Ok(())
    }

    fn fill_quarters_after_r16(&self, conn: &Connection, tm: &TournamentMatch) -> Result<()> {
        let slot = tm.bracket_slot.unwrap_or(0);
        let r16_winner = bracket_match_winner(tm).context(
            "impossible de déterminer le vainqueur (égalité aux points de survivants sur un nul)",
        )?;

        conn.execute(
            "
            UPDATE tournament_matches SET player2 = ?1
            WHERE tournament_id = ?2 AND phase = 'quarter' AND bracket_slot = ?3
            ",
            params![r16_winner, tm.tournament_id, slot],
        )?;
        Ok(())
    }

    fn qualified_players_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
    ) -> Result<std::collections::HashSet<String>> {
        let tournament = self
            .get_in_conn(conn, tournament_id)?
            .context("tournoi introuvable")?;
        let pools = self.list_pools_in_conn(conn, tournament_id)?;
        let top_n = tournament.qualified_per_pool.max(1) as usize;

        let mut qualified = std::collections::HashSet::new();
        for pool in pools
            .into_iter()
            .filter(|pool| is_group_pool(&tournament, pool))
        {
            let mut sorted = pool.players.clone();
            sorted.sort_by(|a, b| {
                b.points
                    .cmp(&a.points)
                    .then_with(|| b.objectives.cmp(&a.objectives))
                    .then_with(|| b.survivors.cmp(&a.survivors))
            });
            for player in sorted.into_iter().take(top_n) {
                qualified.insert(normalize_name(&player.player_name));
            }
        }
        Ok(qualified)
    }

    /// Recalcule les `final_placement` d'un tournoi terminé (après correction d'arbre).
    pub fn refresh_final_placements(&self, tournament_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE tournament_players SET final_placement = NULL WHERE tournament_id = ?1",
            params![tournament_id],
        )?;
        self.assign_final_placements_in_conn(&conn, tournament_id)
    }

    fn assign_final_placements_in_conn(&self, conn: &Connection, tournament_id: i64) -> Result<()> {
        let tournament = self
            .get_in_conn(conn, tournament_id)?
            .context("tournoi introuvable")?;

        if tournament.status != TournamentStatus::Completed {
            return Ok(());
        }

        let bracket_format = BracketFormat::parse(tournament.bracket_format.as_str())
            .unwrap_or(BracketFormat::QuartersDirect);
        let matches = self.list_matches_in_conn(conn, tournament_id)?;
        let placements = compute_bracket_placements(&matches, bracket_format);

        for (player_name, placement) in placements {
            conn.execute(
                "
                UPDATE tournament_players SET final_placement = ?1
                WHERE tournament_id = ?2 AND player_name_key = ?3
                ",
                params![placement, tournament_id, normalize_name(&player_name)],
            )?;
        }

        Ok(())
    }

    fn complete_tournament_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
        _winner: &str,
    ) -> Result<()> {
        let now = now_unix();
        conn.execute(
            "
            UPDATE tournaments SET status = ?1, completed_at = ?2 WHERE id = ?3
            ",
            params![TournamentStatus::Completed.as_str(), now, tournament_id],
        )?;

        self.assign_final_placements_in_conn(conn, tournament_id)?;

        Ok(())
    }

    fn ratings_for_match_in_conn(
        &self,
        conn: &Connection,
        tm: &TournamentMatch,
        _k_factor: f64,
    ) -> Result<(f64, f64)> {
        let p1 = tm.player1.as_ref().context("joueur 1 manquant")?;
        let p2 = tm.player2.as_ref().context("joueur 2 manquant")?;

        let snap1: f64 = conn.query_row(
            "
            SELECT CASE WHEN ?4 = 'pool'
                THEN start_rating
                ELSE bracket_rating END
            FROM tournament_players
            WHERE tournament_id = ?1 AND player_name_key = ?2
            ",
            params![
                tm.tournament_id,
                normalize_name(p1),
                normalize_name(p2),
                tm.phase.as_str(),
            ],
            |row| row.get(0),
        )?;

        let snap2: f64 = conn.query_row(
            "
            SELECT CASE WHEN ?3 = 'pool'
                THEN start_rating
                ELSE bracket_rating END
            FROM tournament_players
            WHERE tournament_id = ?1 AND player_name_key = ?2
            ",
            params![tm.tournament_id, normalize_name(p2), tm.phase.as_str()],
            |row| row.get(0),
        )?;

        Ok((snap1, snap2))
    }

    fn update_pool_standings_in_conn(&self, conn: &Connection, tm: &TournamentMatch) -> Result<()> {
        let p1 = tm.player1.as_ref().context("joueur 1 manquant")?;
        let p2 = tm.player2.as_ref().context("joueur 2 manquant")?;
        let k1 = normalize_name(p1);
        let k2 = normalize_name(p2);

        for (key, pts, obj, surv, win, draw, loss) in [
            (
                k1.as_str(),
                tm.player1_tournament_points as u32,
                tm.player1_objectives as u32,
                tm.player1_survivors as u32,
                matches!(tm.outcome, Some(MatchOutcome::Player1Win)) && !tm.is_forfeit,
                matches!(tm.outcome, Some(MatchOutcome::Draw)),
                matches!(tm.outcome, Some(MatchOutcome::Player2Win)) && !tm.is_forfeit,
            ),
            (
                k2.as_str(),
                tm.player2_tournament_points as u32,
                tm.player2_objectives as u32,
                tm.player2_survivors as u32,
                matches!(tm.outcome, Some(MatchOutcome::Player2Win)) && !tm.is_forfeit,
                matches!(tm.outcome, Some(MatchOutcome::Draw)),
                matches!(tm.outcome, Some(MatchOutcome::Player1Win)) && !tm.is_forfeit,
            ),
        ] {
            conn.execute(
                "
                UPDATE tournament_players SET
                    pool_points = pool_points + ?1,
                    pool_objectives = pool_objectives + ?2,
                    pool_survivors = pool_survivors + ?3
                WHERE tournament_id = ?4 AND player_name_key = ?5
                ",
                params![pts, obj, surv, tm.tournament_id, key],
            )?;
            let _ = (win, draw, loss);
        }
        Ok(())
    }

    pub fn player_tournament_results(
        &self,
        player_name: &str,
    ) -> Result<Vec<PlayerTournamentResult>> {
        let conn = self.conn.lock().unwrap();
        let key = normalize_name(player_name);

        let mut tournament_ids = conn.prepare(
            "
            SELECT DISTINCT tp.tournament_id
            FROM tournament_players tp
            JOIN tournaments t ON t.id = tp.tournament_id
            WHERE tp.player_name_key = ?1 AND t.status = 'completed'
            ",
        )?;
        let ids: Vec<i64> = tournament_ids
            .query_map(params![key], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;

        for tournament_id in ids {
            self.assign_final_placements_in_conn(&conn, tournament_id)?;
        }

        let mut stmt = conn.prepare(
            "
            SELECT t.id, t.name, tp.final_placement, t.completed_at, tr.army_id
            FROM tournament_players tp
            JOIN tournaments t ON t.id = tp.tournament_id
            LEFT JOIN tournament_registrations tr
                ON tr.tournament_id = tp.tournament_id
               AND tr.player_name_key = tp.player_name_key
               AND tr.status = 'approved'
            WHERE tp.player_name_key = ?1 AND t.status = 'completed'
            ORDER BY t.id DESC
            ",
        )?;
        let rows = stmt.query_map(params![key], |row| {
            let placement: Option<u32> = row.get(2)?;
            let label = placement.map(placement_label).unwrap_or_else(|| "—".into());
            Ok(PlayerTournamentResult {
                tournament_id: row.get(0)?,
                tournament_name: row.get(1)?,
                final_placement: placement,
                placement_label: label,
                completed_at: row.get(3)?,
                army_id: row.get(4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn star_counts(&self) -> Result<std::collections::HashMap<String, u32>> {
        let conn = self.conn.lock().unwrap();

        let completed_ids: Vec<i64> = {
            let mut stmt = conn.prepare("SELECT id FROM tournaments WHERE status = 'completed'")?;
            let ids = stmt
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        };
        for tournament_id in completed_ids {
            self.assign_final_placements_in_conn(&conn, tournament_id)?;
        }

        let mut stmt = conn.prepare(
            "
            SELECT player_name, COUNT(*) FROM tournament_players
            WHERE final_placement = 1
            GROUP BY player_name_key
            ",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        })?;
        rows.collect::<Result<std::collections::HashMap<_, _>, _>>()
            .map_err(Into::into)
    }

    pub fn pool_matches_pending_elo(&self, tournament_id: i64) -> Result<Vec<TournamentMatch>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "
            SELECT id FROM tournament_matches
            WHERE tournament_id = ?1 AND phase = 'pool'
              AND status = 'confirmed' AND is_forfeit = 0 AND is_unplayed = 0 AND elo_applied_at IS NULL
            ",
        )?;
        let ids: Vec<i64> = stmt
            .query_map(params![tournament_id], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ids
            .into_iter()
            .filter_map(|id| self.get_match_in_conn(&conn, id).ok().flatten())
            .collect())
    }

    pub fn mark_pool_elo_applied(&self, match_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE tournament_matches SET elo_applied_at = ?1 WHERE id = ?2",
            params![now_unix(), match_id],
        )?;
        Ok(())
    }

    pub fn update_bracket_rating(
        &self,
        tournament_id: i64,
        player_name: &str,
        delta: f64,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "
            UPDATE tournament_players SET
                bracket_rating = bracket_rating + ?1
            WHERE tournament_id = ?2 AND player_name_key = ?3
            ",
            params![delta, tournament_id, normalize_name(player_name)],
        )?;
        Ok(())
    }

    fn create_final_pool_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
        tournament: &Tournament,
    ) -> Result<()> {
        let already: i64 = conn.query_row(
            "
            SELECT COUNT(*) FROM pools
            WHERE tournament_id = ?1 AND position > ?2
            ",
            params![tournament_id, tournament.pool_count],
            |row| row.get(0),
        )?;
        if already > 0 {
            return Ok(());
        }

        let pools = self.list_pools_in_conn(conn, tournament_id)?;
        let group_pools: Vec<Pool> = pools
            .into_iter()
            .filter(|pool| is_group_pool(tournament, pool))
            .collect();
        if group_pools.is_empty() {
            bail!("aucune poule à clôturer");
        }

        let top_n = tournament.qualified_per_pool.max(1) as usize;
        let max_rank = group_pools
            .iter()
            .map(|pool| pool.players.len().min(top_n))
            .max()
            .unwrap_or(0);
        let mut qualified: Vec<String> = Vec::new();
        for rank in 0..max_rank {
            for pool in &group_pools {
                let mut sorted = pool.players.clone();
                sort_pool_standings(&mut sorted);
                if let Some(player) = sorted.get(rank) {
                    qualified.push(player.player_name.clone());
                }
            }
        }
        if qualified.len() < 2 {
            bail!("pas assez de qualifiés pour une poule finale");
        }

        conn.execute(
            "
            INSERT INTO pools (tournament_id, name, position)
            VALUES (?1, ?2, ?3)
            ",
            params![tournament_id, "Poule finale", tournament.pool_count + 1,],
        )?;
        let pool_id = conn.last_insert_rowid();
        for (seed, player_name) in qualified.iter().enumerate() {
            conn.execute(
                "
                INSERT INTO pool_players (pool_id, player_name_key, player_name, seed)
                VALUES (?1, ?2, ?3, ?4)
                ",
                params![
                    pool_id,
                    normalize_name(player_name),
                    player_name,
                    seed as u8,
                ],
            )?;
        }

        // Les matchs de poule finale sont générés après le choix des scénarios `final_pool`.
        Ok(())
    }

    fn extend_pool_scenarios_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
        target_count: usize,
    ) -> Result<()> {
        let current = self.list_scenarios_in_conn(conn, tournament_id, "pool")?;
        if current.is_empty() || current.len() >= target_count {
            return Ok(());
        }
        let existing_slots: HashSet<String> = current.iter().map(|s| s.slot.clone()).collect();
        let mut used: Vec<i64> = current.iter().map(|s| s.scenario_id).collect();
        for letter in pool_scenario_slot_letters(target_count) {
            let slot = letter.to_string();
            if existing_slots.contains(&slot) {
                continue;
            }
            let new_id = self.pick_random_scenario_excluding(conn, &used)?;
            used.push(new_id);
            conn.execute(
                "
                INSERT INTO tournament_scenarios (tournament_id, kind, slot, scenario_id)
                VALUES (?1, 'pool', ?2, ?3)
                ON CONFLICT(tournament_id, kind, slot) DO UPDATE SET scenario_id = excluded.scenario_id
                ",
                params![tournament_id, slot, new_id],
            )?;
        }
        Ok(())
    }

    // --- row helpers ---

    fn get_in_conn(&self, conn: &Connection, id: i64) -> Result<Option<Tournament>> {
        let mut stmt = conn.prepare(&format!("{TOURNAMENT_SELECT} WHERE id = ?1"))?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(row_to_tournament(row)?));
        }
        Ok(None)
    }

    fn list_registrations_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
    ) -> Result<Vec<TournamentRegistration>> {
        let mut stmt = conn.prepare(&format!(
            "{REGISTRATION_SELECT}
            WHERE tournament_id = ?1
            ORDER BY requested_at ASC"
        ))?;
        let rows = stmt.query_map(params![tournament_id], row_to_registration)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn ensure_tournament_exists(&self, conn: &Connection, tournament_id: i64) -> Result<()> {
        if self.get_in_conn(conn, tournament_id)?.is_none() {
            bail!("tournoi introuvable");
        }
        Ok(())
    }

    fn list_scenarios_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
        kind: &str,
    ) -> Result<Vec<TournamentScenarioSlot>> {
        let mut stmt = conn.prepare(
            "
            SELECT ts.kind, ts.slot, ts.scenario_id, s.name, COALESCE(s.slug, '')
            FROM tournament_scenarios ts
            JOIN scenarios s ON s.id = ts.scenario_id
            WHERE ts.tournament_id = ?1 AND ts.kind = ?2
            ORDER BY ts.slot
            ",
        )?;
        let rows = stmt.query_map(params![tournament_id, kind], |row| {
            Ok(TournamentScenarioSlot {
                kind: row.get(0)?,
                slot: row.get(1)?,
                scenario_id: row.get(2)?,
                scenario_name: row.get(3)?,
                scenario_slug: row_text(row, 4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn replace_scenario_kind(
        &self,
        tournament_id: i64,
        kind: &str,
        scenario_ids: &[i64],
        slots: &[&str],
    ) -> Result<Vec<TournamentScenarioSlot>> {
        if scenario_ids.len() != slots.len() {
            bail!("nombre de scénarios incohérent");
        }
        let mut unique = scenario_ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() != scenario_ids.len() {
            bail!("les scénarios doivent être distincts");
        }

        let conn = self.conn.lock().unwrap();
        self.ensure_tournament_exists(&conn, tournament_id)?;
        for id in scenario_ids {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM scenarios WHERE id = ?1)",
                params![id],
                |row| row.get(0),
            )?;
            if !exists {
                bail!("scénario introuvable ({id})");
            }
        }

        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM tournament_scenarios WHERE tournament_id = ?1 AND kind = ?2",
            params![tournament_id, kind],
        )?;
        for (slot, scenario_id) in slots.iter().zip(scenario_ids.iter()) {
            tx.execute(
                "
                INSERT INTO tournament_scenarios (tournament_id, kind, slot, scenario_id)
                VALUES (?1, ?2, ?3, ?4)
                ",
                params![tournament_id, kind, *slot, scenario_id],
            )?;
        }
        tx.commit()?;
        self.list_scenarios_in_conn(&conn, tournament_id, kind)
    }

    fn pick_random_scenario_ids(&self, count: usize) -> Result<Vec<i64>> {
        use rand::seq::SliceRandom;
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "
            SELECT id FROM scenarios
            WHERE pack_id IS NOT NULL
            ORDER BY sort_order, id
            ",
        )?;
        let mut ids: Vec<i64> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if ids.len() < count {
            bail!("pas assez de scénarios dans le catalogue ({})", ids.len());
        }
        ids.shuffle(&mut rand::rng());
        ids.truncate(count);
        Ok(ids)
    }

    fn pick_random_scenario_excluding(&self, conn: &Connection, exclude: &[i64]) -> Result<i64> {
        use rand::seq::SliceRandom;
        let mut stmt = conn.prepare(
            "
            SELECT id FROM scenarios
            WHERE pack_id IS NOT NULL
            ORDER BY sort_order, id
            ",
        )?;
        let mut ids: Vec<i64> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|id| !exclude.contains(id))
            .collect();
        if ids.is_empty() {
            // If everything is used, allow any pack scenario.
            let mut all: Vec<i64> = conn
                .prepare("SELECT id FROM scenarios WHERE pack_id IS NOT NULL")?
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            all.shuffle(&mut rand::rng());
            return all.into_iter().next().context("aucun scénario disponible");
        }
        ids.shuffle(&mut rand::rng());
        ids.into_iter().next().context("aucun scénario disponible")
    }

    fn list_snapshots_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
    ) -> Result<Vec<TournamentPlayerSnapshot>> {
        let mut stmt = conn.prepare(
            "
            SELECT player_name, start_rating, pool_elo_delta, bracket_rating,
                   pool_points, pool_objectives, pool_survivors, final_placement
            FROM tournament_players WHERE tournament_id = ?1
            ",
        )?;
        let rows = stmt.query_map(params![tournament_id], |row| {
            Ok(TournamentPlayerSnapshot {
                player_name: row.get(0)?,
                start_rating: row.get(1)?,
                pool_elo_delta: row.get(2)?,
                bracket_rating: row.get(3)?,
                pool_points: row.get(4)?,
                pool_objectives: row.get(5)?,
                pool_survivors: row.get(6)?,
                final_placement: row.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn list_pools_in_conn(&self, conn: &Connection, tournament_id: i64) -> Result<Vec<Pool>> {
        let mut stmt = conn.prepare(
            "SELECT id, tournament_id, name, position FROM pools WHERE tournament_id = ?1 ORDER BY position",
        )?;
        let pool_rows: Vec<Pool> = stmt
            .query_map(params![tournament_id], |row| {
                Ok(Pool {
                    id: row.get(0)?,
                    tournament_id: row.get(1)?,
                    name: row.get(2)?,
                    position: row.get(3)?,
                    players: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut pools = Vec::new();
        for mut pool in pool_rows {
            pool.players = self.list_pool_players_in_conn(conn, pool.id, tournament_id)?;
            pools.push(pool);
        }
        Ok(pools)
    }

    fn list_pool_players_in_conn(
        &self,
        conn: &Connection,
        pool_id: i64,
        tournament_id: i64,
    ) -> Result<Vec<PoolPlayer>> {
        // Stats (PT/PO/PS) uniquement depuis les matchs de *cette* poule — la poule
        // finale repart donc à zéro, sans report des poules de groupe.
        let mut stmt = conn.prepare(
            "
            SELECT pp.player_name, pp.seed,
                   tr.army_id,
                   tp.start_rating
            FROM pool_players pp
            LEFT JOIN tournament_players tp
                ON tp.tournament_id = ?2 AND tp.player_name_key = pp.player_name_key
            LEFT JOIN tournament_registrations tr
                ON tr.tournament_id = ?2 AND tr.player_name_key = pp.player_name_key
            WHERE pp.pool_id = ?1
            ORDER BY pp.seed
            ",
        )?;
        let mut players: Vec<PoolPlayer> = stmt
            .query_map(params![pool_id, tournament_id], |row| {
                Ok(PoolPlayer {
                    player_name: row.get(0)?,
                    player_display_name: None,
                    army_id: row.get(2)?,
                    seed: row.get(1)?,
                    points: 0,
                    objectives: 0,
                    survivors: 0,
                    wins: 0,
                    draws: 0,
                    losses: 0,
                    rating: row.get(3)?,
                    avatar_url: None,
                    army_matches: None,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let key_to_index: HashMap<String, usize> = players
            .iter()
            .enumerate()
            .map(|(index, player)| (normalize_name(&player.player_name), index))
            .collect();

        let mut match_stmt = conn.prepare(
            "
            SELECT player1, player2,
                   player1_tournament_points, player2_tournament_points,
                   player1_objectives, player2_objectives,
                   player1_survivors, player2_survivors,
                   is_unplayed
            FROM tournament_matches
            WHERE pool_id = ?1 AND status = 'confirmed'
            ",
        )?;
        let match_rows = match_stmt.query_map(params![pool_id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, u8>(2)?,
                row.get::<_, u8>(3)?,
                row.get::<_, u8>(4)?,
                row.get::<_, u8>(5)?,
                row.get::<_, u16>(6)?,
                row.get::<_, u16>(7)?,
                row.get::<_, i64>(8)? != 0,
            ))
        })?;

        for row in match_rows {
            let (p1, p2, tp1, tp2, obj1, obj2, surv1, surv2, is_unplayed) = row?;
            if is_unplayed {
                continue;
            }
            if let Some(name) = p1.as_deref() {
                if let Some(&index) = key_to_index.get(&normalize_name(name)) {
                    let player = &mut players[index];
                    player.points = player.points.saturating_add(u32::from(tp1));
                    player.objectives = player.objectives.saturating_add(u32::from(obj1));
                    player.survivors = player.survivors.saturating_add(u32::from(surv1));
                }
            }
            if let Some(name) = p2.as_deref() {
                if let Some(&index) = key_to_index.get(&normalize_name(name)) {
                    let player = &mut players[index];
                    player.points = player.points.saturating_add(u32::from(tp2));
                    player.objectives = player.objectives.saturating_add(u32::from(obj2));
                    player.survivors = player.survivors.saturating_add(u32::from(surv2));
                }
            }
        }

        Ok(players)
    }

    fn list_matches_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
    ) -> Result<Vec<TournamentMatch>> {
        let mut stmt =
            conn.prepare("SELECT id FROM tournament_matches WHERE tournament_id = ?1 ORDER BY id")?;
        let ids: Vec<i64> = stmt
            .query_map(params![tournament_id], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;

        let mut matches = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(tm) = self.get_match_in_conn(conn, id)? {
                matches.push(tm);
            }
        }
        Ok(matches)
    }

    fn get_match_in_conn(&self, conn: &Connection, id: i64) -> Result<Option<TournamentMatch>> {
        let mut stmt = conn.prepare(
            "
            SELECT tm.id, tm.tournament_id, tm.phase, tm.pool_id, tm.bracket_slot,
                   tm.player1, tm.player2,
                   tm.player1_objectives, tm.player2_objectives,
                   tm.player1_survivors, tm.player2_survivors,
                   tm.player1_tournament_points, tm.player2_tournament_points,
                   tm.outcome, tm.is_forfeit, tm.forfeit_player,
                   tm.player1_elo_delta, tm.player2_elo_delta,
                   tm.player1_rating_used, tm.player2_rating_used,
                   tm.elo_applied_at, tm.status,
                   tm.submitted_by_user_id, tm.submitted_at,
                   tm.confirmed_by_user_id, tm.confirmed_at,
                   tm.scenario_id, tm.scenario_other,
                   COALESCE(s.name, tm.scenario_other),
                   NULLIF(TRIM(s.slug), ''),
                   tm.player1_army_id, tm.player2_army_id, tm.played_at, tm.is_unplayed,
                   tm.player1_army_list_code, tm.player2_army_list_code,
                   tm.player1_army_list_id, tm.player2_army_list_id,
                   tm.elo_match_id
            FROM tournament_matches tm
            LEFT JOIN scenarios s ON s.id = tm.scenario_id
            WHERE tm.id = ?1
            ",
        )?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            let mut tm = row_to_tournament_match(row)?;
            self.enrich_match_list_slots_in_conn(conn, &mut tm)?;
            return Ok(Some(tm));
        }
        Ok(None)
    }

    fn enrich_match_list_slots_in_conn(
        &self,
        conn: &Connection,
        tm: &mut TournamentMatch,
    ) -> Result<()> {
        let use_final_lists = match_uses_final_phase_lists_in_conn(conn, tm)?;
        if let Some(name) = tm.player1.as_deref() {
            if let Some(reg) =
                self.registration_for_player_in_conn(conn, tm.tournament_id, &normalize_name(name))?
            {
                tm.player1_list_slot = infer_registration_list_slot(
                    &reg,
                    use_final_lists,
                    tm.player1_army_list_code.as_deref(),
                );
            }
        }
        if let Some(name) = tm.player2.as_deref() {
            if let Some(reg) =
                self.registration_for_player_in_conn(conn, tm.tournament_id, &normalize_name(name))?
            {
                tm.player2_list_slot = infer_registration_list_slot(
                    &reg,
                    use_final_lists,
                    tm.player2_army_list_code.as_deref(),
                );
            }
        }
        Ok(())
    }

    /// Parties ELO liées à un résultat tournoi encore en attente de confirmation.
    pub fn unconfirmed_result_elo_match_ids(&self) -> Result<HashSet<u64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "
            SELECT elo_match_id FROM tournament_matches
            WHERE elo_match_id IS NOT NULL AND status = 'submitted'
            ",
        )?;
        let ids = stmt
            .query_map([], |row| row.get::<_, i64>(0).map(|id| id as u64))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(ids)
    }

    pub fn pool_name(&self, pool_id: i64) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT name FROM pools WHERE id = ?1",
            params![pool_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn elo_match_pool_id(&self, elo_match_id: u64) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "
            SELECT tm.pool_id
            FROM tournament_matches tm
            WHERE tm.elo_match_id = ?1 AND tm.pool_id IS NOT NULL
            ",
            params![elo_match_id as i64],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn elo_match_pool_name(&self, elo_match_id: u64) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "
            SELECT p.name
            FROM tournament_matches tm
            JOIN pools p ON p.id = tm.pool_id
            WHERE tm.elo_match_id = ?1
            ",
            params![elo_match_id as i64],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn find_match_by_elo_match_id(&self, elo_match_id: u64) -> Result<Option<TournamentMatch>> {
        let conn = self.conn.lock().unwrap();
        let id: Option<i64> = conn
            .query_row(
                "SELECT id FROM tournament_matches WHERE elo_match_id = ?1",
                params![elo_match_id as i64],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => self.get_match_in_conn(&conn, id),
            None => Ok(None),
        }
    }

    /// True si une ligne de tournoi pointe encore vers ce match (vue ou placeholder).
    pub fn is_elo_match_linked(&self, elo_match_id: u64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let linked: bool = conn.query_row(
            "
            SELECT EXISTS(
                SELECT 1 FROM tournament_match_rows WHERE match_id = ?1
            )
            ",
            params![elo_match_id as i64],
            |row| row.get(0),
        )?;
        Ok(linked)
    }

    pub fn set_elo_match_id(&self, match_id: i64, elo_match_id: Option<u64>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE tournament_matches SET elo_match_id = ?1 WHERE id = ?2",
            params![elo_match_id.map(|id| id as i64), match_id],
        )?;
        Ok(())
    }

    /// `match_id` réel de `tournament_match_rows` (y compris placeholder `to_be_played`,
    /// masqué par la vue `elo_match_id`).
    pub fn linked_match_row(&self, tournament_match_id: i64) -> Result<Option<(u64, String)>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "
            SELECT t.match_id, COALESCE(m.status, '')
            FROM tournament_match_rows t
            LEFT JOIN matches m ON m.id = t.match_id
            WHERE t.id = ?1 AND t.match_id IS NOT NULL
            ",
            params![tournament_match_id],
            |row| {
                let id: i64 = row.get(0)?;
                let status: String = row.get(1)?;
                Ok((id as u64, status))
            },
        )
        .optional()
        .context("lecture du match lié")
    }

    /// Après suppression d'une partie liée : détache et recrée un placeholder
    /// `to_be_played` si le match tournoi est encore `scheduled`.
    pub fn restore_to_be_played_after_partie_delete(
        &self,
        tournament_match_id: i64,
        player1: &str,
        player2: &str,
        tournament_id: i64,
        phase: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM tournament_match_rows WHERE id = ?1",
                params![tournament_match_id],
                |row| row.get(0),
            )
            .context("match tournoi introuvable")?;
        if status != "scheduled" {
            conn.execute(
                "
                UPDATE tournament_match_rows
                SET match_id = NULL
                WHERE id = ?1
                ",
                params![tournament_match_id],
            )?;
            return Ok(());
        }

        conn.execute(
            "
            UPDATE tournament_match_rows
            SET match_id = NULL
            WHERE id = ?1
            ",
            params![tournament_match_id],
        )?;

        conn.execute(
            "
            INSERT INTO matches (
                player1, player2, outcome,
                player1_old, player1_new, player2_old, player2_new,
                player1_objectives, player1_survivors, player2_objectives, player2_survivors,
                tournament_id, tournament_phase,
                status, counts_for_elo, recorded_at
            ) VALUES (
                ?1, ?2, '',
                0, 0, 0, 0,
                0, 0, 0, 0,
                ?3, ?4,
                'to_be_played', 0, 0
            )
            ",
            params![player1, player2, tournament_id, phase],
        )?;
        let new_id = conn.last_insert_rowid();
        conn.execute(
            "
            UPDATE tournament_match_rows
            SET match_id = ?1
            WHERE id = ?2
            ",
            params![new_id, tournament_match_id],
        )?;
        Ok(())
    }

    /// Passe un placeholder `to_be_played` en `in_progress` (même id, pas de doublon).
    pub fn promote_to_be_played_match(
        &self,
        match_id: u64,
        player1_army_id: u32,
        player2_army_id: u32,
        created_by: &str,
        tournament_phase: Option<&str>,
        scenario_id: Option<i64>,
        scenario_other: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let updated = conn.execute(
            "
            UPDATE matches SET
                status = 'in_progress',
                player1_army_id = ?2,
                player2_army_id = ?3,
                created_by = ?4,
                tournament_phase = COALESCE(?5, tournament_phase),
                scenario_id = COALESCE(?6, scenario_id),
                scenario_other = COALESCE(?7, scenario_other),
                outcome = '',
                partie_step = CASE
                    WHEN COALESCE(?6, scenario_id) IS NOT NULL THEN 'secondaires'
                    WHEN TRIM(COALESCE(?7, scenario_other, '')) <> '' THEN 'lieutenant'
                    ELSE 'scenario'
                END,
                recorded_at = CAST(strftime('%s','now') AS INTEGER)
            WHERE id = ?1 AND status = 'to_be_played'
            ",
            params![
                match_id as i64,
                player1_army_id,
                player2_army_id,
                created_by,
                tournament_phase,
                scenario_id,
                scenario_other,
            ],
        )?;
        if updated == 0 {
            bail!("match placeholder introuvable ou déjà démarré");
        }
        Ok(())
    }

    fn registration_for_player_in_conn(
        &self,
        conn: &Connection,
        tournament_id: i64,
        player_key: &str,
    ) -> Result<Option<TournamentRegistration>> {
        let mut stmt = conn.prepare(
            "
            SELECT id FROM tournament_registrations
            WHERE tournament_id = ?1 AND player_name_key = ?2
            ",
        )?;
        let mut rows = stmt.query(params![tournament_id, player_key])?;
        if let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            return self.get_registration_in_conn(conn, id);
        }
        Ok(None)
    }

    fn get_registration_in_conn(
        &self,
        conn: &Connection,
        id: i64,
    ) -> Result<Option<TournamentRegistration>> {
        let mut stmt = conn.prepare(&format!("{REGISTRATION_SELECT} WHERE id = ?1"))?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(row_to_registration(row)?));
        }
        Ok(None)
    }
}

fn next_bracket_phase(phase: TournamentPhase) -> Option<TournamentPhase> {
    match phase {
        TournamentPhase::RoundOf16 => Some(TournamentPhase::Quarter),
        TournamentPhase::Quarter => Some(TournamentPhase::Semi),
        TournamentPhase::Semi => Some(TournamentPhase::Final),
        TournamentPhase::Final => None,
        TournamentPhase::Pool => None,
    }
}

fn phase_order(phase: TournamentPhase) -> u8 {
    match phase {
        TournamentPhase::Pool => 0,
        TournamentPhase::RoundOf16 => 1,
        TournamentPhase::Quarter => 2,
        TournamentPhase::Semi => 3,
        TournamentPhase::Final => 4,
    }
}

fn compare_matches_for_recompute(a: &TournamentMatch, b: &TournamentMatch) -> std::cmp::Ordering {
    phase_order(a.phase)
        .cmp(&phase_order(b.phase))
        .then(
            a.bracket_slot
                .unwrap_or(0)
                .cmp(&b.bracket_slot.unwrap_or(0)),
        )
        .then(a.id.cmp(&b.id))
}

fn player_is_in_match(tm: &TournamentMatch, player_name: &str) -> bool {
    let key = normalize_name(player_name);
    tm.player1
        .as_deref()
        .is_some_and(|name| normalize_name(name) == key)
        || tm
            .player2
            .as_deref()
            .is_some_and(|name| normalize_name(name) == key)
}

/// Le joueur qui devait valider devient l'auteur de la saisie.
fn submission_should_move(actor: &MatchActor, tm: &TournamentMatch) -> bool {
    if tm.status != TournamentMatchStatus::Submitted {
        return false;
    }
    let Some(name) = actor.player_name.as_deref() else {
        return false;
    };
    player_is_in_match(tm, name) && tm.submitted_by_user_id != Some(actor.user_id)
}

fn outcome_from_objectives(player1_objectives: u8, player2_objectives: u8) -> MatchOutcome {
    if player1_objectives > player2_objectives {
        MatchOutcome::Player1Win
    } else if player2_objectives > player1_objectives {
        MatchOutcome::Player2Win
    } else {
        MatchOutcome::Draw
    }
}

fn bracket_winner_from_scores(
    player1: &str,
    player2: &str,
    p1_obj: u8,
    p2_obj: u8,
    p1_surv: u16,
    p2_surv: u16,
) -> Result<String> {
    match outcome_from_objectives(p1_obj, p2_obj) {
        MatchOutcome::Player1Win => Ok(player1.to_string()),
        MatchOutcome::Player2Win => Ok(player2.to_string()),
        MatchOutcome::Draw => {
            if p1_surv > p2_surv {
                Ok(player1.to_string())
            } else if p2_surv > p1_surv {
                Ok(player2.to_string())
            } else {
                bail!("match nul : égalité aux points de survivants")
            }
        }
    }
}

fn outcome_to_str(outcome: MatchOutcome) -> &'static str {
    match outcome {
        MatchOutcome::Player1Win => "player1_win",
        MatchOutcome::Player2Win => "player2_win",
        MatchOutcome::Draw => "draw",
    }
}

fn parse_outcome(value: &str) -> Option<MatchOutcome> {
    match value {
        "player1_win" => Some(MatchOutcome::Player1Win),
        "player2_win" => Some(MatchOutcome::Player2Win),
        "draw" => Some(MatchOutcome::Draw),
        _ => None,
    }
}

fn registration_list_filled(value: &Option<String>) -> bool {
    value.as_ref().is_some_and(|s| !s.trim().is_empty())
}

fn registration_lists_fully_validated(registration: &TournamentRegistration) -> bool {
    registration.lists_fully_validated()
}

fn is_group_pool(tournament: &Tournament, pool: &Pool) -> bool {
    (pool.position as u32) <= u32::from(tournament.pool_count)
}

fn is_final_pool(tournament: &Tournament, pool: &Pool) -> bool {
    tournament.structure == TournamentStructure::PoolsFinal && !is_group_pool(tournament, pool)
}

fn scenario_letter_map(scenarios: &[TournamentScenarioSlot]) -> HashMap<char, i64> {
    scenarios
        .iter()
        .filter_map(|s| {
            let letter = s.slot.chars().next()?;
            Some((letter, s.scenario_id))
        })
        .collect()
}

/// Listes de phase finale (arbre, ou poule finale) plutôt que listes de poule.
fn match_uses_final_phase_lists_in_conn(conn: &Connection, tm: &TournamentMatch) -> Result<bool> {
    if tm.phase != TournamentPhase::Pool {
        return Ok(true);
    }
    let Some(pool_id) = tm.pool_id else {
        return Ok(false);
    };
    let found = conn
        .query_row(
            "
            SELECT 1
            FROM tournaments t
            JOIN pools p ON p.tournament_id = t.id
            WHERE t.id = ?1
              AND p.id = ?2
              AND t.structure = 'pools_final'
              AND p.position > t.pool_count
            ",
            params![tm.tournament_id, pool_id],
            |_| Ok(()),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Match de poule appartenant à la poule finale (pas une poule de groupe).
pub fn match_is_final_pool(tournament: &Tournament, pools: &[Pool], tm: &TournamentMatch) -> bool {
    if tm.phase != TournamentPhase::Pool {
        return false;
    }
    let Some(pool_id) = tm.pool_id else {
        return false;
    };
    pools
        .iter()
        .find(|pool| pool.id == pool_id)
        .is_some_and(|pool| is_final_pool(tournament, pool))
}

fn player_has_started_group_pool_match_in_conn(
    conn: &Connection,
    tournament_id: i64,
    tournament: &Tournament,
    player_key: &str,
) -> Result<bool> {
    let pools = list_pool_positions_in_conn(conn, tournament_id)?;
    let group_ids: Vec<i64> = pools
        .into_iter()
        .filter(|(_, position)| (*position as u32) <= u32::from(tournament.pool_count))
        .map(|(id, _)| id)
        .collect();
    player_has_started_pool_ids_match_in_conn(conn, tournament_id, player_key, &group_ids)
}

fn player_has_started_final_phase_match_in_conn(
    conn: &Connection,
    tournament_id: i64,
    tournament: &Tournament,
    player_key: &str,
) -> Result<bool> {
    if tournament.structure.uses_bracket() {
        let found = conn
            .query_row(
                "
                SELECT 1 FROM tournament_matches
                WHERE tournament_id = ?1
                  AND phase != 'pool'
                  AND elo_match_id IS NOT NULL
                  AND (
                    LOWER(TRIM(COALESCE(player1, ''))) = ?2
                    OR LOWER(TRIM(COALESCE(player2, ''))) = ?2
                  )
                LIMIT 1
                ",
                params![tournament_id, player_key],
                |_| Ok(()),
            )
            .optional()?;
        return Ok(found.is_some());
    }
    if tournament.structure != TournamentStructure::PoolsFinal {
        return Ok(false);
    }
    let pools = list_pool_positions_in_conn(conn, tournament_id)?;
    let final_ids: Vec<i64> = pools
        .into_iter()
        .filter(|(_, position)| (*position as u32) > u32::from(tournament.pool_count))
        .map(|(id, _)| id)
        .collect();
    player_has_started_pool_ids_match_in_conn(conn, tournament_id, player_key, &final_ids)
}

fn player_has_started_pool_ids_match_in_conn(
    conn: &Connection,
    tournament_id: i64,
    player_key: &str,
    pool_ids: &[i64],
) -> Result<bool> {
    if pool_ids.is_empty() {
        return Ok(false);
    }
    let placeholders = pool_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
    let sql = format!(
        "
        SELECT 1 FROM tournament_matches
        WHERE tournament_id = ?
          AND phase = 'pool'
          AND elo_match_id IS NOT NULL
          AND pool_id IN ({placeholders})
          AND (
            LOWER(TRIM(COALESCE(player1, ''))) = ?
            OR LOWER(TRIM(COALESCE(player2, ''))) = ?
          )
        LIMIT 1
        "
    );
    let mut params: Vec<rusqlite::types::Value> = vec![tournament_id.into()];
    for id in pool_ids {
        params.push((*id).into());
    }
    params.push(player_key.to_string().into());
    params.push(player_key.to_string().into());
    let mut stmt = conn.prepare(&sql)?;
    let found = stmt
        .query_row(rusqlite::params_from_iter(params), |_| Ok(()))
        .optional()?;
    Ok(found.is_some())
}

fn list_pool_positions_in_conn(conn: &Connection, tournament_id: i64) -> Result<Vec<(i64, u8)>> {
    let mut stmt =
        conn.prepare("SELECT id, position FROM pools WHERE tournament_id = ?1 ORDER BY position")?;
    let rows = stmt.query_map(params![tournament_id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, u8>(1)?))
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn insert_round_robin_matches(
    conn: &Connection,
    tournament_id: i64,
    pool: &Pool,
    letter_to_id: &HashMap<char, i64>,
) -> Result<()> {
    let mut players = pool.players.clone();
    players.sort_by_key(|player| player.seed);
    let n = players.len();
    let pairs = pool_round_robin_pairs(n);
    for (i, j) in pairs {
        let p1 = &players[i];
        let p2 = &players[j];
        let scenario_id = pool_scenario_letter(n, p1.seed as usize, p2.seed as usize)
            .and_then(|letter| letter_to_id.get(&letter).copied());
        conn.execute(
            "
            INSERT INTO tournament_matches
                (tournament_id, phase, pool_id, player1, player2, status, scenario_id)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ",
            params![
                tournament_id,
                TournamentPhase::Pool.as_str(),
                pool.id,
                p1.player_name,
                p2.player_name,
                TournamentMatchStatus::Scheduled.as_str(),
                scenario_id,
            ],
        )?;
    }
    Ok(())
}

/// Recalcule les matchs à jouer d'une poule : conserve les matchs déjà progressés,
/// régénère les scheduled restants selon le round-robin à jour.
fn rebuild_pool_playable_matches(
    conn: &Connection,
    tournament_id: i64,
    pool: &Pool,
    letter_to_id: &HashMap<char, i64>,
) -> Result<()> {
    conn.execute(
        "
        DELETE FROM tournament_matches
        WHERE tournament_id = ?1
          AND pool_id = ?2
          AND phase = 'pool'
          AND status = 'scheduled'
          AND elo_match_id IS NULL
          AND is_forfeit = 0
          AND is_unplayed = 0
        ",
        params![tournament_id, pool.id],
    )?;

    let mut kept_pairs: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "
            SELECT player1, player2 FROM tournament_matches
            WHERE tournament_id = ?1 AND pool_id = ?2 AND phase = 'pool'
              AND player1 IS NOT NULL AND player2 IS NOT NULL
            ",
        )?;
        let rows = stmt.query_map(params![tournament_id, pool.id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            kept_pairs.push(row?);
        }
    }

    let mut players = pool.players.clone();
    players.sort_by_key(|player| player.seed);
    let n = players.len();
    let pairs = pool_round_robin_pairs(n);
    for (i, j) in pairs {
        let p1 = &players[i];
        let p2 = &players[j];
        let already = kept_pairs.iter().any(|(a, b)| {
            let a = normalize_name(a);
            let b = normalize_name(b);
            let x = normalize_name(&p1.player_name);
            let y = normalize_name(&p2.player_name);
            (a == x && b == y) || (a == y && b == x)
        });
        if already {
            continue;
        }
        let scenario_id = pool_scenario_letter(n, p1.seed as usize, p2.seed as usize)
            .and_then(|letter| letter_to_id.get(&letter).copied());
        conn.execute(
            "
            INSERT INTO tournament_matches
                (tournament_id, phase, pool_id, player1, player2, status, scenario_id)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ",
            params![
                tournament_id,
                TournamentPhase::Pool.as_str(),
                pool.id,
                p1.player_name,
                p2.player_name,
                TournamentMatchStatus::Scheduled.as_str(),
                scenario_id,
            ],
        )?;
    }
    Ok(())
}

fn row_to_tournament(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tournament> {
    let status_str: String = row.get(3)?;
    let format_str: String = row.get(5)?;
    let structure_str: String = row.get(11)?;
    Ok(Tournament {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        status: TournamentStatus::parse(&status_str).unwrap_or(TournamentStatus::Draft),
        pool_count: row.get(4)?,
        bracket_format: BracketFormat::parse(&format_str).unwrap_or(BracketFormat::QuartersDirect),
        created_at: row.get(6)?,
        started_at: row.get(7)?,
        pools_finalized_at: row.get(8)?,
        completed_at: row.get(9)?,
        list_validator_user_id: row.get(10)?,
        list_validator_display_name: None,
        structure: TournamentStructure::parse(&structure_str)
            .unwrap_or(TournamentStructure::PoolsBracket),
        swiss_rounds: row.get(12)?,
        qualified_per_pool: row.get(13)?,
        pools_end_at: row.get(14)?,
    })
}

fn row_to_registration(row: &rusqlite::Row<'_>) -> rusqlite::Result<TournamentRegistration> {
    let status_str: String = row.get(4)?;
    let army_list_1: Option<String> = row.get(10)?;
    let army_list_2: Option<String> = row.get(11)?;
    let bracket_list_1: Option<String> = row.get(12)?;
    let bracket_list_2: Option<String> = row.get(13)?;
    let has_text = |value: &Option<String>| value.as_ref().is_some_and(|s| !s.trim().is_empty());
    Ok(TournamentRegistration {
        id: row.get(0)?,
        tournament_id: row.get(1)?,
        player_name: row.get(2)?,
        player_display_name: None,
        user_id: row.get(3)?,
        status: RegistrationStatus::parse(&status_str).unwrap_or(RegistrationStatus::Pending),
        waitlist_position: row.get(5)?,
        requested_at: row.get(6)?,
        reviewed_at: row.get(7)?,
        reviewed_by: row.get(8)?,
        army_id: row.get(9)?,
        has_army_lists: has_text(&army_list_1),
        has_bracket_lists: has_text(&bracket_list_1),
        has_army_list_2: has_text(&army_list_2),
        has_bracket_list_2: has_text(&bracket_list_2),
        army_list_1,
        army_list_2,
        bracket_list_1,
        bracket_list_2,
        army_list_1_id: row.get(14)?,
        army_list_2_id: row.get(15)?,
        bracket_list_1_id: row.get(16)?,
        bracket_list_2_id: row.get(17)?,
        army_list_1_validated: row.get::<_, i64>(18)? != 0,
        army_list_2_validated: row.get::<_, i64>(19)? != 0,
    })
}

fn row_to_tournament_match(row: &rusqlite::Row<'_>) -> rusqlite::Result<TournamentMatch> {
    let phase_str: String = row.get(2)?;
    let outcome: Option<String> = row.get(13)?;
    let status_str: String = row.get(21)?;
    Ok(TournamentMatch {
        id: row.get(0)?,
        tournament_id: row.get(1)?,
        phase: TournamentPhase::parse(&phase_str).unwrap_or(TournamentPhase::Pool),
        pool_id: row.get(3)?,
        bracket_slot: row.get(4)?,
        player1: row.get(5)?,
        player2: row.get(6)?,
        player1_display_name: None,
        player2_display_name: None,
        player1_objectives: row.get(7)?,
        player2_objectives: row.get(8)?,
        player1_survivors: row.get(9)?,
        player2_survivors: row.get(10)?,
        player1_tournament_points: row.get(11)?,
        player2_tournament_points: row.get(12)?,
        outcome: outcome.and_then(|v| parse_outcome(&v)),
        is_forfeit: row.get::<_, i64>(14)? != 0,
        forfeit_player: row.get(15)?,
        forfeit_player_display_name: None,
        player1_elo_delta: row.get(16)?,
        player2_elo_delta: row.get(17)?,
        player1_rating_used: row.get(18)?,
        player2_rating_used: row.get(19)?,
        elo_applied_at: row.get(20)?,
        status: TournamentMatchStatus::parse(&status_str)
            .unwrap_or(TournamentMatchStatus::Scheduled),
        submitted_by_user_id: row.get(22)?,
        submitted_at: row.get(23)?,
        confirmed_by_user_id: row.get(24)?,
        confirmed_at: row.get(25)?,
        scenario_id: row.get(26)?,
        scenario_other: row.get(27)?,
        scenario_name: row.get(28)?,
        scenario_slug: row_opt_text(row, 29)?,
        player1_army_id: row.get(30)?,
        player2_army_id: row.get(31)?,
        played_at: row.get(32)?,
        is_unplayed: row.get::<_, i64>(33)? != 0,
        player1_army_list_code: row.get(34)?,
        player2_army_list_code: row.get(35)?,
        player1_army_list_id: row.get(36)?,
        player2_army_list_id: row.get(37)?,
        player1_list_slot: None,
        player2_list_slot: None,
        elo_match_id: row.get::<_, Option<i64>>(38)?.map(|id| id as u64),
    })
}

fn registration_army_id_in_conn(
    conn: &Connection,
    tournament_id: i64,
    player_name: &str,
) -> Result<Option<u32>> {
    let mut stmt = conn.prepare(
        "
        SELECT army_id FROM tournament_registrations
        WHERE tournament_id = ?1 AND player_name_key = ?2
        ",
    )?;
    let mut rows = stmt.query(params![tournament_id, normalize_name(player_name)])?;
    if let Some(row) = rows.next()? {
        let army_id: Option<u32> = row.get(0)?;
        return Ok(army_id);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn registration_with_lists(
        pool_1: &str,
        pool_2: &str,
        final_1: &str,
        final_2: &str,
    ) -> TournamentRegistration {
        TournamentRegistration {
            id: 1,
            tournament_id: 1,
            player_name: "Joueur".into(),
            player_display_name: None,
            user_id: None,
            status: RegistrationStatus::Approved,
            waitlist_position: None,
            requested_at: 0,
            reviewed_at: None,
            reviewed_by: None,
            army_id: None,
            army_list_1: Some(pool_1.into()),
            army_list_2: Some(pool_2.into()),
            army_list_1_id: None,
            army_list_2_id: None,
            bracket_list_1: Some(final_1.into()),
            bracket_list_2: Some(final_2.into()),
            bracket_list_1_id: None,
            bracket_list_2_id: None,
            has_army_lists: true,
            has_bracket_lists: true,
            has_army_list_2: true,
            has_bracket_list_2: true,
            army_list_1_validated: true,
            army_list_2_validated: true,
        }
    }

    #[test]
    fn final_phase_slot_uses_bracket_lists() {
        let registration = registration_with_lists("POOL1", "POOL2", "FINAL1", "FINAL2");

        assert_eq!(
            registration_list_for_slot(&registration, false, 1).unwrap(),
            "POOL1"
        );
        assert_eq!(
            registration_list_for_slot(&registration, false, 2).unwrap(),
            "POOL2"
        );
        assert_eq!(
            registration_list_for_slot(&registration, true, 1).unwrap(),
            "FINAL1"
        );
        assert_eq!(
            registration_list_for_slot(&registration, true, 2).unwrap(),
            "FINAL2"
        );
        assert_eq!(
            infer_registration_list_slot(&registration, true, Some("FINAL2")),
            Some(2)
        );
        assert_eq!(
            infer_registration_list_slot(&registration, false, Some("POOL1")),
            Some(1)
        );
        assert_eq!(
            infer_registration_list_slot(&registration, true, Some("POOL1")),
            None
        );
    }

    fn temp_copy_of_db() -> (std::path::PathBuf, TournamentStore) {
        let src = Path::new("data/poissonnerie.db");
        if !src.exists() {
            panic!("data/poissonnerie.db introuvable pour les tests");
        }
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dst = std::env::temp_dir().join(format!("poissonnerie-test-{suffix}.db"));
        fs::copy(src, &dst).unwrap();
        let store = TournamentStore::open(&dst).unwrap();
        (dst, store)
    }

    #[test]
    fn correct_match_score_persists_objectives() {
        let (db_path, store) = temp_copy_of_db();
        let before = store.get_match(1).unwrap().unwrap();
        assert_eq!(before.status, TournamentMatchStatus::Confirmed);

        let request = SubmitMatchRequest {
            player1_objectives: 3,
            player2_objectives: 7,
            player1_survivors: 42,
            player2_survivors: 84,
            player1_army_id: None,
            player2_army_id: None,
            player1_list_slot: None,
            player2_list_slot: None,
            scenario_id: None,
            scenario_other: None,
        };

        let (updated, _) = store.correct_match_score(1, &request, 32.0, None).unwrap();
        assert_eq!(updated.player1_objectives, 3);
        assert_eq!(updated.player2_objectives, 7);
        assert_eq!(updated.player1_survivors, 42);
        assert_eq!(updated.player2_survivors, 84);

        let reloaded = store.get_match(1).unwrap().unwrap();
        assert_eq!(reloaded.player1_objectives, 3);
        assert_eq!(reloaded.player2_objectives, 7);

        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn correct_match_score_clears_forfeit_and_unplayed() {
        let (db_path, store) = temp_copy_of_db();
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "
            UPDATE tournament_matches SET
                player1_objectives = 0, player2_objectives = 0,
                player1_survivors = 0, player2_survivors = 0,
                player1_tournament_points = 5, player2_tournament_points = 0,
                outcome = 'player1_win', is_forfeit = 1, is_unplayed = 0,
                forfeit_player = 'player2', status = 'confirmed'
            WHERE id = 1
            ",
            [],
        )
        .unwrap();
        drop(conn);

        let request = SubmitMatchRequest {
            player1_objectives: 6,
            player2_objectives: 2,
            player1_survivors: 100,
            player2_survivors: 40,
            player1_army_id: None,
            player2_army_id: None,
            player1_list_slot: None,
            player2_list_slot: None,
            scenario_id: None,
            scenario_other: None,
        };

        let (updated, _) = store.correct_match_score(1, &request, 32.0, None).unwrap();
        assert!(!updated.is_forfeit);
        assert!(!updated.is_unplayed);
        assert!(updated.forfeit_player.is_none());
        assert_eq!(updated.player1_objectives, 6);
        assert_eq!(updated.player2_objectives, 2);
        assert_eq!(updated.outcome, Some(MatchOutcome::Player1Win));
        assert_eq!(updated.player1_tournament_points, 5);
        assert_eq!(updated.player2_tournament_points, 0);

        let conn = store.conn.lock().unwrap();
        conn.execute(
            "
            UPDATE tournament_matches SET
                player1_objectives = 0, player2_objectives = 0,
                player1_survivors = 0, player2_survivors = 0,
                player1_tournament_points = 0, player2_tournament_points = 0,
                outcome = '', is_forfeit = 0, is_unplayed = 1,
                forfeit_player = NULL, status = 'confirmed'
            WHERE id = 1
            ",
            [],
        )
        .unwrap();
        drop(conn);

        let request = SubmitMatchRequest {
            player1_objectives: 4,
            player2_objectives: 4,
            player1_survivors: 80,
            player2_survivors: 60,
            player1_army_id: None,
            player2_army_id: None,
            player1_list_slot: None,
            player2_list_slot: None,
            scenario_id: None,
            scenario_other: None,
        };

        let (updated, _) = store.correct_match_score(1, &request, 32.0, None).unwrap();
        assert!(!updated.is_forfeit);
        assert!(!updated.is_unplayed);
        assert_eq!(updated.outcome, Some(MatchOutcome::Draw));
        assert_eq!(updated.player1_tournament_points, 2);
        assert_eq!(updated.player2_tournament_points, 2);

        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn reopen_unplayed_match_accepts_a_later_result() {
        let (db_path, store) = temp_copy_of_db();
        let before = store.get_match(1).unwrap().unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "
            UPDATE tournament_matches SET
                player1_objectives = 0, player2_objectives = 0,
                player1_survivors = 0, player2_survivors = 0,
                player1_tournament_points = 0, player2_tournament_points = 0,
                outcome = '', is_forfeit = 0, is_unplayed = 1,
                forfeit_player = NULL, status = 'confirmed',
                confirmed_by_user_id = 1, confirmed_at = 10, played_at = 10
            WHERE id = 1
            ",
            [],
        )
        .unwrap();
        drop(conn);

        let reopened = store.reopen_unplayed(1).unwrap();
        assert!(!reopened.is_unplayed);
        assert_eq!(reopened.status, TournamentMatchStatus::Scheduled);
        assert!(reopened.outcome.is_none());
        assert!(reopened.played_at.is_none());
        assert!(reopened.confirmed_at.is_none());

        let conn = store.conn.lock().unwrap();
        conn.execute(
            "
            UPDATE tournament_matches SET
                status = 'confirmed', is_unplayed = 1, played_at = 10, confirmed_at = 10
            WHERE id = 1
            ",
            [],
        )
        .unwrap();
        drop(conn);

        let forfeited = store
            .declare_forfeit(1, before.player2.as_deref().unwrap(), 1, true, None)
            .unwrap();
        assert!(forfeited.is_forfeit);
        assert!(!forfeited.is_unplayed);
        assert_eq!(forfeited.status, TournamentMatchStatus::Submitted);

        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn correcting_unconfirmed_score_moves_validation_to_the_other_player() {
        let (db_path, store) = temp_copy_of_db();
        let before = store.get_match(1).unwrap().unwrap();
        let player1 = before.player1.clone().unwrap();
        let player2 = before.player2.clone().unwrap();

        let conn = store.conn.lock().unwrap();
        conn.execute(
            "
            UPDATE tournament_matches
            SET status = 'submitted', submitted_by_user_id = 10, submitted_at = 1
            WHERE id = 1
            ",
            [],
        )
        .unwrap();
        drop(conn);

        let request = SubmitMatchRequest {
            player1_objectives: 2,
            player2_objectives: 9,
            player1_survivors: 30,
            player2_survivors: 70,
            player1_army_id: None,
            player2_army_id: None,
            player1_list_slot: None,
            player2_list_slot: None,
            scenario_id: None,
            scenario_other: None,
        };

        let author = MatchActor {
            user_id: 10,
            is_admin: false,
            player_name: Some(player1.clone()),
        };
        let (kept, _) = store
            .correct_match_score(1, &request, 32.0, Some(&author))
            .unwrap();
        assert_eq!(kept.status, TournamentMatchStatus::Submitted);
        assert_eq!(kept.submitted_by_user_id, Some(10));
        assert_eq!(kept.player2_objectives, 9);

        let validator = MatchActor {
            user_id: 20,
            is_admin: false,
            player_name: Some(player2),
        };
        let (moved, _) = store
            .correct_match_score(1, &request, 32.0, Some(&validator))
            .unwrap();
        assert_eq!(moved.status, TournamentMatchStatus::Submitted);
        assert_eq!(moved.submitted_by_user_id, Some(20));

        let outsider = MatchActor {
            user_id: 30,
            is_admin: false,
            player_name: Some("personne".to_string()),
        };
        let rejected = store.correct_match_score(1, &request, 32.0, Some(&outsider));
        assert!(rejected.is_err());

        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn sync_coupe_2_bracket_after_draw_semi() {
        let path = Path::new("data/poissonnerie.db");
        if !path.exists() {
            return;
        }

        let store = TournamentStore::open(path).unwrap();
        store.sync_bracket_progression(2).unwrap();

        let final_match = store.get_match(98).unwrap().expect("finale coupe 2");
        assert_eq!(final_match.player1.as_deref(), Some("Ayadan"));
        assert_eq!(final_match.player2.as_deref(), Some("Kantain"));
    }

    #[test]
    fn coupe_10_top_four_includes_kantain() {
        use crate::tournament::compute_top_four;

        let path = Path::new("data/poissonnerie.db");
        if !path.exists() {
            return;
        }

        let store = TournamentStore::open(path).unwrap();
        let tournament = store
            .list()
            .unwrap()
            .into_iter()
            .find(|t| t.name.contains("Poissonnerie 10"))
            .expect("coupe 10 introuvable");

        let conn = store.conn.lock().unwrap();
        let matches = store.list_matches_in_conn(&conn, tournament.id).unwrap();
        drop(conn);

        let top_four = compute_top_four(&matches);
        let names: Vec<_> = top_four.iter().map(|e| e.player_name.as_str()).collect();
        assert!(
            names.iter().any(|n| n.eq_ignore_ascii_case("Kantain")),
            "Kantain devrait être dans le top 4, got {names:?}"
        );
        assert_eq!(top_four.len(), 4, "le top 4 devrait avoir 4 entrées");
    }

    #[test]
    fn update_format_swiss_before_start() {
        let (db_path, store) = temp_copy_of_db();
        let tournament = store
            .create(&CreateTournamentRequest {
                name: "Format test".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();
        assert_eq!(tournament.structure, TournamentStructure::PoolsBracket);
        assert_eq!(tournament.qualified_per_pool, 3);

        let updated = store
            .update_format(
                tournament.id,
                &UpdateTournamentFormatRequest {
                    structure: "swiss".into(),
                    swiss_rounds: Some(7),
                    pool_count: None,
                    qualified_per_pool: None,
                },
            )
            .unwrap();
        assert_eq!(updated.structure, TournamentStructure::Swiss);
        assert_eq!(updated.swiss_rounds, 7);

        let pools_final = store
            .update_format(
                tournament.id,
                &UpdateTournamentFormatRequest {
                    structure: "pools_final".into(),
                    swiss_rounds: None,
                    pool_count: Some(2),
                    qualified_per_pool: Some(3),
                },
            )
            .unwrap();
        assert_eq!(pools_final.structure, TournamentStructure::PoolsFinal);
        assert_eq!(pools_final.pool_count, 2);
        assert_eq!(pools_final.qualified_per_pool, 3);

        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn submit_result_via_view_closes_linked_in_progress_match() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("poissonnerie-close-tm-{suffix}.db"));
        let _ = fs::remove_file(&db_path);
        let store = TournamentStore::open(&db_path).unwrap();
        let tournament = store
            .create(&CreateTournamentRequest {
                name: "Close via trigger".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();

        {
            let conn = store.conn.lock().unwrap();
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
            let conn = store.conn.lock().unwrap();
            conn.query_row(
                "SELECT id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let placeholder = store.linked_match_row(tm_id).unwrap().unwrap();
        store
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
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "
                UPDATE tournament_matches
                SET status = 'submitted',
                    outcome = 'player1_win',
                    player1_objectives = 4,
                    player2_objectives = 1,
                    player1_survivors = 100,
                    player2_survivors = 50,
                    submitted_at = 1
                WHERE id = ?1
                ",
                params![tm_id],
            )
            .unwrap();
            let status: String = conn
                .query_row(
                    "SELECT status FROM matches WHERE id = ?1",
                    params![placeholder.0 as i64],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(status, "completed");
        }

        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn restore_to_be_played_after_partie_delete_recreates_placeholder() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("poissonnerie-restore-tb-{suffix}.db"));
        let _ = fs::remove_file(&db_path);
        let store = TournamentStore::open(&db_path).unwrap();
        let tournament = store
            .create(&CreateTournamentRequest {
                name: "Restore placeholder".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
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
            let conn = store.conn.lock().unwrap();
            conn.query_row(
                "SELECT id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let placeholder = store.linked_match_row(tm_id).unwrap().unwrap();
        store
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
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE tournament_match_rows SET match_id = NULL WHERE id = ?1",
                params![tm_id],
            )
            .unwrap();
            conn.execute("DELETE FROM matches WHERE id = ?1", params![placeholder.0 as i64])
                .unwrap();
        }

        store
            .restore_to_be_played_after_partie_delete(tm_id, "Alice", "Bob", tournament.id, "pool")
            .unwrap();

        let restored = store.linked_match_row(tm_id).unwrap().unwrap();
        assert_eq!(restored.1, "to_be_played");
        assert!(restored.0 > 0);

        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn set_elo_match_id_replaces_to_be_played_without_fk_error() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("poissonnerie-fk-tm-{suffix}.db"));
        let _ = fs::remove_file(&db_path);
        let store = TournamentStore::open(&db_path).unwrap();
        let tournament = store
            .create(&CreateTournamentRequest {
                name: "FK test".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();

        {
            let conn = store.conn.lock().unwrap();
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
            let conn = store.conn.lock().unwrap();
            conn.query_row(
                "SELECT id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let placeholder = store.linked_match_row(tm_id).unwrap().unwrap();
        assert_eq!(placeholder.1, "to_be_played");

        let live_id = {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "
                INSERT INTO matches (
                    player1, player2, outcome,
                    player1_old, player1_new, player2_old, player2_new,
                    player1_objectives, player1_survivors, player2_objectives, player2_survivors,
                    status, counts_for_elo, recorded_at, tournament_id, tournament_phase
                ) VALUES (
                    'Alice', 'Bob', '',
                    1000, 1000, 1000, 1000,
                    0, 0, 0, 0,
                    'in_progress', 0, 0, ?1, 'pool'
                )
                ",
                params![tournament.id],
            )
            .unwrap();
            conn.last_insert_rowid() as u64
        };

        store
            .set_elo_match_id(tm_id, Some(live_id))
            .expect("remplacer to_be_played ne doit pas violer la FK");

        let linked = store.linked_match_row(tm_id).unwrap().unwrap();
        assert_eq!(linked.0, live_id);
        assert_eq!(linked.1, "in_progress");

        let placeholder_left: i64 = {
            let conn = store.conn.lock().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM matches WHERE id = ?1",
                params![placeholder.0 as i64],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(placeholder_left, 0);

        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn forfeit_keeps_players_and_relinks_a_detached_match() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!("poissonnerie-ff-players-{suffix}.db"));
        let _ = fs::remove_file(&db_path);
        let store = TournamentStore::open(&db_path).unwrap();
        let tournament = store
            .create(&CreateTournamentRequest {
                name: "Forfait joueurs".into(),
                bracket_format: "round_of_16".into(),
            })
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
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
            let conn = store.conn.lock().unwrap();
            conn.query_row(
                "SELECT id FROM tournament_match_rows WHERE tournament_id = ?1",
                params![tournament.id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };

        let forfeited = store
            .declare_forfeit(tm_id, "Bob", 1, true, None)
            .unwrap();
        assert_eq!(forfeited.player1.as_deref(), Some("Alice"));
        assert_eq!(forfeited.player2.as_deref(), Some("Bob"));
        assert_eq!(forfeited.forfeit_player.as_deref(), Some("Bob"));
        assert_eq!(forfeited.outcome, Some(MatchOutcome::Player1Win));
        assert_eq!(forfeited.player1_tournament_points, 5);
        assert_eq!(forfeited.player2_tournament_points, 0);
        assert!(forfeited.elo_match_id.is_none());

        // Un save hors mémoire ne doit pas effacer les joueurs du forfait.
        let board = crate::store::Leaderboard::load(&db_path).unwrap();
        board.save(&db_path).unwrap();
        let after_save = store.get_match(tm_id).unwrap().unwrap();
        assert_eq!(after_save.player1.as_deref(), Some("Alice"));
        assert_eq!(after_save.player2.as_deref(), Some("Bob"));
        assert!(after_save.is_forfeit);
        assert_eq!(after_save.forfeit_player.as_deref(), Some("Bob"));

        let cancelled = store.cancel_forfeit(tm_id, true).unwrap();
        assert_eq!(cancelled.player1.as_deref(), Some("Alice"));
        assert_eq!(cancelled.player2.as_deref(), Some("Bob"));
        assert!(!cancelled.is_forfeit);
        assert_eq!(cancelled.status, TournamentMatchStatus::Scheduled);

        let confirmed = store
            .declare_forfeit(tm_id, "Alice", 1, true, None)
            .and_then(|_| store.confirm_match(tm_id, 2, true, None, 32.0))
            .unwrap();
        assert_eq!(confirmed.player1.as_deref(), Some("Alice"));
        assert_eq!(confirmed.player2.as_deref(), Some("Bob"));
        assert_eq!(confirmed.status, TournamentMatchStatus::Confirmed);

        // Ancien bug : elo_match_id = NULL détachait la ligne et effaçait les joueurs.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE tournament_match_rows SET match_id = NULL, status = 'scheduled', is_forfeit = 0 WHERE id = ?1",
                params![tm_id],
            )
            .unwrap();
        }
        drop(store);
        let store = TournamentStore::open(&db_path).unwrap();
        let restored = store.get_match(tm_id).unwrap().unwrap();
        assert_eq!(restored.player1.as_deref(), Some("Alice"));
        assert_eq!(restored.player2.as_deref(), Some("Bob"));

        let _ = fs::remove_file(db_path);
    }
}
