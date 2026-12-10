#![allow(clippy::result_large_err)]
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::Status;

use crate::converters::{map_expense, split_method_from_db};
use crate::manager::client::{self, BudgetClient, CategoryClient};
use crate::manager::repository::{
    CategoryUpdate, ExpenseFilter, ExpenseUpdate, SharingRepository, SplitUpdate,
};
use crate::pb::service::budget::BudgetRole;
use crate::pb::service::sharing::{
    AcceptJoinLinkResponse, Expense, JoinLink, Settlement, SettlementConfirmation, SplitMethod,
};
use philand_crypto::sha256_hex;
use philand_random::{random_string, uuid_v4};

pub mod split_math;

pub mod settlement;

/// Authenticated participant context extracted from gRPC metadata.
///
/// `participant_id` is the bare id; for members it's the identity-service
/// user_id, for guests it's `g_<uuid>`. `display_name` is what the
/// UI shows. `is_guest` lets the handler apply guest-specific
/// authorization (e.g. cannot call admin RPCs). `budget_role` is the
/// parent's Budget role, only meaningful for members; for guests it is
/// always `Contributor` (the only role a guest can have).
#[derive(Debug, Clone)]
pub struct ParticipantContext {
    pub participant_id: String,
    pub display_name: String,
    pub is_guest: bool,
    pub budget_role: BudgetRole,
}

/// Re-exported from `split_math` so the rest of the crate keeps a
/// single import path (`crate::manager::biz::ByItemInput`).
pub use split_math::{ByItemInput, ItemAssignmentInput};

/// The effective split of an expense update: the split method plus the
/// computed legs. `None` legs mean "keep the current split".
type ComputedSplit = (SplitMethod, Option<Vec<(String, i64, i64)>>);

pub struct SharingBiz {
    pub repo: Arc<SharingRepository>,
    pub budget_client: Arc<Mutex<BudgetClient>>,
    pub category_client: Option<Arc<Mutex<CategoryClient>>>,
    pub identity_client: Arc<Mutex<client::IdentityClient>>,
    notifier: Option<Arc<crate::manager::notifier::Notifier>>,
}

impl SharingBiz {
    pub fn new(
        repo: SharingRepository,
        budget_client: BudgetClient,
        category_client: Option<CategoryClient>,
        identity_client: client::IdentityClient,
    ) -> Self {
        Self {
            repo: Arc::new(repo),
            budget_client: Arc::new(Mutex::new(budget_client)),
            category_client: category_client.map(|c| Arc::new(Mutex::new(c))),
            identity_client: Arc::new(Mutex::new(identity_client)),
            notifier: None,
        }
    }

    /// Publishes expense / settlement / comment notifications through the notify outbox.
    pub fn with_notifier(mut self, notifier: crate::manager::notifier::Notifier) -> Self {
        self.notifier = Some(Arc::new(notifier));
        self
    }

    /// Best-effort display name of the acting user (falls back to the id).
    async fn actor_name(&self, budget_id: &str, user_id: &str) -> String {
        self.find_participant_display_name(budget_id, user_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| user_id.to_string())
    }

    /// Map an internal failure to a gRPC status.
    ///
    /// The raw driver error (table / column names, SQL fragments) is
    /// logged server-side only — the gateway copies the status message
    /// verbatim into the HTTP error body, so it must not leak internals
    /// to the client.
    fn internal(e: impl ToString) -> Status {
        let detail = e.to_string();
        tracing::error!(error = %detail, "sharing service internal error");
        Status::internal("Internal server error")
    }

    /// Map a repository error to a gRPC status, keeping the "not found"
    /// case distinguishable from a genuine internal failure.
    fn map_repo_error(e: anyhow::Error) -> Status {
        if e.downcast_ref::<crate::manager::repository::ExpenseUpdateError>()
            .is_some()
        {
            return Status::not_found("Expense not found");
        }
        Self::internal(e)
    }

    // -----------------------------------------------------------------------
    // Role helpers
    // -----------------------------------------------------------------------

    async fn assert_member(&self, budget_id: &str, user_id: &str) -> Result<(), Status> {
        // Guests (id starts with "g_") are always treated as members
        // for sharing-budget purposes — they joined via a valid link.
        if user_id.starts_with("g_") {
            return Ok(());
        }
        let role = self
            .budget_client
            .lock()
            .await
            .check_role(user_id, budget_id)
            .await?;
        if role == BudgetRole::Unspecified {
            return Err(Status::permission_denied("Not a member of this budget"));
        }
        self.ensure_member_participant_row(budget_id, user_id).await;
        Ok(())
    }

    async fn assert_contributor(&self, budget_id: &str, user_id: &str) -> Result<(), Status> {
        // Guests are always Contributor within the sharing budget
        // (the persona is "can add expenses + comments but cannot
        // manage budget-level settings").
        if user_id.starts_with("g_") {
            return Ok(());
        }
        let role = self
            .budget_client
            .lock()
            .await
            .check_role(user_id, budget_id)
            .await?;
        if matches!(role, BudgetRole::Unspecified | BudgetRole::Viewer) {
            return Err(Status::permission_denied(
                "Requires Contributor role or higher",
            ));
        }
        self.ensure_member_participant_row(budget_id, user_id).await;
        Ok(())
    }

    /// Rejects writes on archived budgets (FAILED_PRECONDITION).
    async fn assert_writable(&self, budget_id: &str) -> Result<(), Status> {
        let status = self
            .budget_client
            .lock()
            .await
            .get_status(budget_id)
            .await?;
        client::ensure_writable(&status)
    }

    pub async fn archive_budget(&self, user_id: &str, budget_id: &str) -> Result<String, Status> {
        self.assert_member(budget_id, user_id).await?;
        self.set_status(user_id, budget_id, "archived", "budget.archived")
            .await
    }

    pub async fn reopen_budget(&self, user_id: &str, budget_id: &str) -> Result<String, Status> {
        self.assert_member(budget_id, user_id).await?;
        self.set_status(user_id, budget_id, "active", "budget.reopened")
            .await
    }

    async fn set_status(
        &self,
        user_id: &str,
        budget_id: &str,
        status: &str,
        action: &str,
    ) -> Result<String, Status> {
        if user_id.starts_with("g_") {
            return Err(Status::permission_denied(
                "Guests cannot change budget status",
            ));
        }
        // Budget service enforces Owner/Manager.
        self.budget_client
            .lock()
            .await
            .set_status(user_id, budget_id, status)
            .await?;
        let _ = self
            .repo
            .record_activity(
                budget_id,
                user_id,
                user_id,
                action,
                "budget",
                budget_id,
                "{}",
                chrono::Utc::now().timestamp(),
            )
            .await;
        Ok(status.to_string())
    }

    /// Idempotently insert the caller's `sharing_participants` row so
    /// downstream balance/expense queries see them. Errors are logged
    /// but never propagated — the member has already passed the
    /// budget-role check and a transient upsert failure must not
    /// block the request. Public so handlers that don't go through
    /// `assert_*` (e.g. `list_participants`) can still self-heal.
    pub async fn ensure_member_participant_row(&self, budget_id: &str, user_id: &str) {
        if user_id.starts_with("g_") {
            return;
        }
        let org_id = {
            let mut bc = self.budget_client.lock().await;
            match bc.get_budget_org_id(user_id, budget_id).await {
                Ok(Some(o)) => o,
                Ok(None) => {
                    tracing::warn!(
                        budget_id,
                        user_id,
                        "get_budget_org_id returned None for member — skipping participant row upsert"
                    );
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        error = ?e,
                        budget_id,
                        user_id,
                        "get_budget_org_id failed"
                    );
                    return;
                }
            }
        };
        if let Err(e) = self
            .repo
            .upsert_member_participant(budget_id, user_id, "", &org_id)
            .await
        {
            tracing::warn!(
                error = ?e,
                budget_id,
                user_id,
                "lazy member participant upsert failed"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Expense management
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn add_expense(
        &self,
        user_id: &str,
        budget_id: &str,
        paid_by: &str,
        total_amount: i64,
        description: &str,
        expense_date: &str,
        category_id: Option<&str>,
        split_method: SplitMethod,
        legs: Vec<(String, i64, i64)>, // (user_id, amount, weight) — only for non-BY_ITEM
        items: Vec<ByItemInput>,       // only for BY_ITEM
    ) -> Result<Expense, Status> {
        self.assert_contributor(budget_id, user_id).await?;
        self.assert_writable(budget_id).await?;

        // Category must belong to the same budget when provided.
        if let Some(cid) = category_id {
            if !cid.is_empty() {
                if let Some(cat_client) = &self.category_client {
                    cat_client
                        .lock()
                        .await
                        .validate_category_in_budget(budget_id, cid)
                        .await?;
                }
                // If category_client is None (unit-test path), skip the
                // network check. Integration tests will exercise it.
            }
        }

        let computed_legs: Vec<(String, i64, i64)> =
            split_math::compute_split(split_method, total_amount, &legs, &items)
                .map_err(Status::invalid_argument)?;

        let db = self
            .repo
            .create_expense(
                budget_id,
                paid_by,
                total_amount,
                description,
                expense_date,
                category_id,
                split_method,
                &computed_legs,
                user_id,
            )
            .await
            .map_err(Self::internal)?;

        // If BY_ITEM, persist the items + assignments now.
        if split_method == SplitMethod::ByItem && !items.is_empty() {
            // Items + assignments are persisted alongside the legs for
            // richer reporting (and so proto responses can echo them
            // back). A failure here is logged but does not roll back
            // the expense — the legs are the source of truth for
            // balances.
            if let Err(e) = self.repo.insert_items(&db.id, &items).await {
                tracing::error!(
                    error = ?e,
                    expense_id = %db.id,
                    "BY_ITEM items persistence failed; expense is still recorded"
                );
            }
        }

        let legs_db = self.repo.get_legs(&db.id).await.map_err(Self::internal)?;
        let items_db = self.repo.get_items(&db.id).await.map_err(Self::internal)?;

        // Best-effort activity log for the new expense. Look up the
        // actor's display name from sharing_participants so guests see
        // their own name (not the raw g_<uuid>).
        let actor_display_name = self
            .find_participant_display_name(budget_id, paid_by)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| paid_by.to_string());
        let _ = self
            .repo
            .record_activity(
                budget_id,
                user_id,
                &actor_display_name,
                "expense.added",
                "expense",
                &db.id,
                &serde_json::json!({ "amount": total_amount, "description": description })
                    .to_string(),
                chrono::Utc::now().timestamp(),
            )
            .await;

        if let Some(n) = &self.notifier {
            let recipients = crate::manager::notifier::member_ids(
                legs_db
                    .iter()
                    .map(|l| l.user_id.as_str())
                    .chain(std::iter::once(paid_by)),
            );
            let name = self.actor_name(budget_id, user_id).await;
            n.send(crate::manager::notifier::expense_added_event(
                budget_id,
                &db.id,
                user_id,
                &name,
                recipients,
                description,
                total_amount,
            ))
            .await;
        }

        Ok(map_expense(db, legs_db, items_db))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_expense(
        &self,
        user_id: &str,
        expense_id: &str,
        paid_by: &str,
        total_amount: i64,
        description: &str,
        expense_date: &str,
        category_id: Option<&str>,
        split_method: SplitMethod,
        legs: Vec<(String, i64, i64)>,
        items: Vec<ByItemInput>,
    ) -> Result<Expense, Status> {
        let old = self
            .repo
            .get_expense(expense_id)
            .await
            .map_err(|_| Status::not_found("Expense not found"))?;
        self.assert_contributor(&old.budget_id, user_id).await?;
        self.assert_writable(&old.budget_id).await?;

        // Permission: creator, budget Owner or Manager.
        if old.created_by != user_id {
            let role = if user_id.starts_with("g_") {
                BudgetRole::Contributor
            } else {
                self.budget_client
                    .lock()
                    .await
                    .check_role(user_id, &old.budget_id)
                    .await?
            };
            if !matches!(role, BudgetRole::Owner | BudgetRole::Manager) {
                return Err(Status::permission_denied(
                    "Only the expense creator, a manager or an owner can edit this expense",
                ));
            }
        }

        if let Some(cid) = category_id {
            if !cid.is_empty() {
                if let Some(cat_client) = &self.category_client {
                    cat_client
                        .lock()
                        .await
                        .validate_category_in_budget(&old.budget_id, cid)
                        .await?;
                }
            }
        }

        // The wire types are non-optional (proto3 strings / ints), so
        // "the caller did not supply this field" is encoded as:
        //   description  -> empty string
        //   category_id  -> empty string (the handler maps it to None)
        //   split_method -> SPLIT_METHOD_UNSPECIFIED (0)
        //   legs / items -> empty
        // Every field the caller did not supply keeps its current value
        // instead of being overwritten with a blank.
        let description_supplied = !description.is_empty();
        let category_supplied = category_id.map(|c| !c.is_empty()).unwrap_or(false);

        let old_legs = self
            .repo
            .get_legs(expense_id)
            .await
            .map_err(Self::internal)?;
        let current_legs: Vec<(String, i64, i64)> = old_legs
            .iter()
            .map(|l| (l.user_id.clone(), l.amount, l.weight))
            .collect();

        // The split (method + legs) is only replaced when the caller
        // described a new one — an update that only touches the
        // description must not silently re-split the expense.
        let split_supplied = split_method != SplitMethod::Unspecified;
        let legs_supplied = !legs.is_empty() || !items.is_empty();
        let (eff_method, computed_legs): ComputedSplit = if legs_supplied {
            let method = if split_supplied {
                split_method
            } else {
                split_method_from_db(&old.split_method)
            };
            let computed = split_math::compute_split(method, total_amount, &legs, &items)
                .map_err(Status::invalid_argument)?;
            (method, Some(computed))
        } else if total_amount != old.total_amount {
            // The total changed but no new legs were supplied: the
            // current amounts no longer add up to it, so re-derive
            // them from the current participants (same users, same
            // weights) to keep the balance re-apply zero-sum.
            let method = split_method_from_db(&old.split_method);
            let computed = split_math::compute_split(method, total_amount, &current_legs, &[])
                .map_err(Status::invalid_argument)?;
            (method, Some(computed))
        } else {
            (split_method_from_db(&old.split_method), None)
        };
        let split = match computed_legs {
            Some(ref computed) => SplitUpdate::Replace {
                method: eff_method,
                legs: computed,
                items: &items,
            },
            None => SplitUpdate::Keep,
        };

        let db = self
            .repo
            .patch_expense(
                expense_id,
                &ExpenseUpdate {
                    paid_by,
                    total_amount,
                    description: if description_supplied {
                        Some(description)
                    } else {
                        None
                    },
                    expense_date,
                    category_id: if category_supplied {
                        CategoryUpdate::Set(category_id.unwrap_or_default())
                    } else {
                        CategoryUpdate::Keep
                    },
                    split,
                },
            )
            .await
            .map_err(Self::map_repo_error)?;
        let legs_db = self
            .repo
            .get_legs(expense_id)
            .await
            .map_err(Self::internal)?;
        let items_db = self
            .repo
            .get_items(expense_id)
            .await
            .map_err(Self::internal)?;

        let mut changes = serde_json::Map::new();
        if old.total_amount != db.total_amount {
            changes.insert(
                "amount".into(),
                serde_json::json!({"from": old.total_amount, "to": db.total_amount}),
            );
        }
        if old.description != db.description {
            changes.insert(
                "description".into(),
                serde_json::json!({"from": old.description, "to": db.description}),
            );
        }
        if old.paid_by != db.paid_by {
            changes.insert(
                "paid_by".into(),
                serde_json::json!({"from": old.paid_by, "to": db.paid_by}),
            );
        }
        if old.expense_date != db.expense_date {
            changes.insert(
                "expense_date".into(),
                serde_json::json!({"from": old.expense_date, "to": db.expense_date}),
            );
        }
        let old_split: Vec<(String, i64)> = {
            let mut v: Vec<_> = old_legs
                .iter()
                .map(|l| (l.user_id.clone(), l.amount))
                .collect();
            v.sort();
            v
        };
        let new_split: Vec<(String, i64)> = {
            let mut v: Vec<_> = legs_db
                .iter()
                .map(|l| (l.user_id.clone(), l.amount))
                .collect();
            v.sort();
            v
        };
        if old_split != new_split {
            changes.insert("split".into(), serde_json::json!(true));
        }
        let actor = self
            .find_participant_display_name(&old.budget_id, user_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| user_id.to_string());
        let _ = self
            .repo
            .record_activity(
                &old.budget_id,
                user_id,
                &actor,
                "expense_updated",
                "expense",
                expense_id,
                &serde_json::json!({ "description": db.description, "changes": changes })
                    .to_string(),
                chrono::Utc::now().timestamp(),
            )
            .await;
        Ok(map_expense(db, legs_db, items_db))
    }

    pub async fn get_expense(&self, user_id: &str, expense_id: &str) -> Result<Expense, Status> {
        let db = self
            .repo
            .get_expense(expense_id)
            .await
            .map_err(|_| Status::not_found("Expense not found"))?;
        self.assert_member(&db.budget_id, user_id).await?;
        let legs = self
            .repo
            .get_legs(expense_id)
            .await
            .map_err(Self::internal)?;
        let items = self
            .repo
            .get_items(expense_id)
            .await
            .map_err(Self::internal)?;
        Ok(map_expense(db, legs, items))
    }

    pub async fn get_balances(
        &self,
        user_id: &str,
        budget_id: &str,
    ) -> Result<Vec<crate::pb::service::sharing::Participant>, Status> {
        self.assert_member(budget_id, user_id).await?;
        let balances = self
            .repo
            .get_balances(budget_id)
            .await
            .map_err(Self::internal)?;
        Ok(balances
            .into_iter()
            .map(|b| crate::pb::service::sharing::Participant {
                user_id: b.user_id,
                display_name: String::new(), // resolved by frontend from member list
                email: String::new(),
                net_balance: b.net_balance,
            })
            .collect())
    }

    pub async fn list_expenses(
        &self,
        user_id: &str,
        budget_id: &str,
        filter: &ExpenseFilter,
    ) -> Result<(Vec<Expense>, i64, i64), Status> {
        self.assert_member(budget_id, user_id).await?;
        let (rows, total, sum) = self
            .repo
            .list_expenses_filtered(budget_id, filter)
            .await
            .map_err(Self::internal)?;
        let mut result = Vec::with_capacity(rows.len());
        for db in rows {
            let legs = self.repo.get_legs(&db.id).await.map_err(Self::internal)?;
            let items = self.repo.get_items(&db.id).await.map_err(Self::internal)?;
            result.push(map_expense(db, legs, items));
        }
        Ok((result, total, sum))
    }

    pub async fn delete_expense(&self, user_id: &str, expense_id: &str) -> Result<(), Status> {
        let db = self
            .repo
            .get_expense(expense_id)
            .await
            .map_err(|_| Status::not_found("Expense not found"))?;
        self.assert_contributor(&db.budget_id, user_id).await?;
        self.assert_writable(&db.budget_id).await?;

        // Ownership rule (Bead 0.1): only the expense creator OR a budget
        // owner can delete. Any other contributor is rejected with
        // permission_denied. The check_role gRPC call also requires the
        // caller's x-user-id metadata to be propagated (see BudgetClient::check_role).
        let is_creator = db.created_by == user_id;
        let is_budget_owner = matches!(
            self.budget_client
                .lock()
                .await
                .check_role(user_id, &db.budget_id)
                .await?,
            BudgetRole::Owner
        );
        if !is_creator && !is_budget_owner {
            return Err(Status::permission_denied(
                "Only the expense creator or a budget owner can delete this expense",
            ));
        }

        self.repo
            .delete_expense(expense_id)
            .await
            .map_err(Self::internal)?;

        // Best-effort activity log for the delete. Wrapped in `let _` so
        // a logging failure never blocks a successful delete.
        let _ = self
            .repo
            .record_activity(
                &db.budget_id,
                user_id,
                user_id,
                "expense.deleted",
                "expense",
                expense_id,
                &serde_json::json!({
                    "description": db.description,
                    "amount": db.total_amount,
                })
                .to_string(),
                chrono::Utc::now().timestamp(),
            )
            .await;

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Settlement — debt minimization algorithm
    //
    // Algorithm:
    //   1. Collect all net balances (positive = owed to, negative = owes)
    //   2. Greedily pair largest creditor with largest debtor
    //   3. Settle the minimum of the two amounts
    //   4. Repeat until all balances are zero
    //   Result: at most N-1 transfers for N participants
    // -----------------------------------------------------------------------

    pub async fn calculate_settlement(
        &self,
        user_id: &str,
        budget_id: &str,
        bearer: &str,
    ) -> Result<Settlement, Status> {
        self.assert_member(budget_id, user_id).await?;

        let balances = self
            .repo
            .get_balances(budget_id)
            .await
            .map_err(Self::internal)?;

        // Subtract confirmed payments from each user's balance.
        // Payment (A -> B, 100) means: A's debt was reduced by 100 (balance moves toward 0),
        // B's credit was reduced by 100 (balance moves toward 0). So A += amount, B -= amount.
        let payments = self
            .repo
            .list_confirmation_amounts(budget_id)
            .await
            .map_err(Self::internal)?;
        let mut net: HashMap<String, i64> = HashMap::new();
        for b in balances.into_iter().filter(|b| b.net_balance != 0) {
            net.insert(b.user_id, b.net_balance);
        }
        for (from, to, amount) in payments {
            *net.entry(from).or_insert(0) += amount;
            *net.entry(to).or_insert(0) -= amount;
        }

        // Resolve display names from the identity service so transfers
        // aren't labeled with raw user_id UUIDs. Same pattern as
        // `list_participants_typed` and `list_activity`.
        let org_id = {
            let mut bc = self.budget_client.lock().await;
            match bc.get_budget_org_id(user_id, budget_id).await {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!(
                        "get_budget_org_id (calculate_settlement) failed for budget {}: {} — falling back to user_id labels",
                        budget_id,
                        e
                    );
                    None
                }
            }
        };
        let org_users = if let Some(org_id) = org_id {
            let mut ic = self.identity_client.lock().await;
            match ic.list_org_users(bearer, &org_id).await {
                Ok(u) => u,
                Err(e) => {
                    tracing::warn!(
                        "list_org_users (calculate_settlement) failed for org {}: {} — falling back to user_id labels",
                        org_id,
                        e
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let by_user: std::collections::HashMap<String, client::OrgUserInfo> = org_users
            .into_iter()
            .filter(|u| !u.user_id.is_empty())
            .map(|u| (u.user_id.clone(), u))
            .collect();

        // Build signed balance list: (user_id, name, net_balance).
        // `name` is the real display name from identity when available;
        // falls back to the user_id (frontend's `useParticipantNameLookup`
        // will then resolve the rest, but for member legs the identity
        // name is the source of truth).
        let lookup_name = |uid: &str| -> String {
            // Guest IDs start with "g_" — never appear in identity.
            // For those, return the user_id so the UI's participant
            // lookup (which knows the guest-typed name) takes over.
            if uid.starts_with("g_") {
                return uid.to_string();
            }
            by_user
                .get(uid)
                .map(|u| {
                    if u.display_name.is_empty() {
                        uid.to_string()
                    } else {
                        u.display_name.clone()
                    }
                })
                .unwrap_or_else(|| uid.to_string())
        };

        let signed: Vec<(String, String, i64)> = net
            .into_iter()
            .filter(|(_, v)| *v != 0)
            .map(|(uid, balance)| (uid.clone(), lookup_name(&uid), balance))
            .collect();

        let transfers = settlement::greedy_settle(&signed);

        Ok(Settlement {
            budget_id: budget_id.to_string(),
            transfers,
        })
    }

    // -----------------------------------------------------------------------
    // Join links
    // -----------------------------------------------------------------------

    pub async fn generate_join_link(
        &self,
        user_id: &str,
        budget_id: &str,
    ) -> Result<JoinLink, Status> {
        // Archived budgets reject every write — check before anything
        // else so no member row is written either.
        self.assert_writable(budget_id).await?;
        self.assert_contributor(budget_id, user_id).await?;
        // Fetch org_id so guests can later enrich participant names without
        // a member JWT (org_id is stored in the join link and participant rows).
        let org_id = {
            let mut bc = self.budget_client.lock().await;
            bc.get_budget_org_id(user_id, budget_id)
                .await
                .map_err(Self::internal)?
                .ok_or_else(|| Status::internal("budget has no org_id"))?
        };
        let (_id, token, expires_at) = self
            .repo
            .create_join_link(budget_id, user_id, &org_id)
            .await
            .map_err(Self::internal)?;
        let join_url = format!("/join-budget?token={token}");
        Ok(JoinLink {
            token,
            budget_id: budget_id.to_string(),
            join_url,
            expires_at,
        })
    }

    pub async fn accept_join_link(
        &self,
        token: &str,
        user_id: &str,
        display_name: &str,
    ) -> Result<AcceptJoinLinkResponse, Status> {
        let (budget_id, _org_id, generating_user_id) = self
            .repo
            .get_join_link_with_creator(token)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Join link not found or expired"))?;

        // Joining is a write on the budget — an archived budget rejects
        // it before any member is added.
        self.assert_writable(&budget_id).await?;

        // Idempotency: if already a member, return success without re-adding.
        let role = self
            .budget_client
            .lock()
            .await
            .check_role(user_id, &budget_id)
            .await?;
        if role != BudgetRole::Unspecified {
            self.remember_member_name(&budget_id, user_id, display_name)
                .await;
            return Ok(AcceptJoinLinkResponse {
                success: true,
                budget_id: budget_id.clone(),
            });
        }

        // Add the new member as a Contributor, on behalf of the link creator.
        // `add_member_as` uses the system-actor bypass so we don't need the
        // creator to be a Manager/Owner of the budget at the time of accept.
        self.budget_client
            .lock()
            .await
            .add_member_as(
                &budget_id,
                &generating_user_id,
                user_id,
                BudgetRole::Contributor,
            )
            .await?;

        self.remember_member_name(&budget_id, user_id, display_name)
            .await;
        tracing::info!(
            "User {user_id} joined budget {budget_id} via link from {generating_user_id}"
        );
        Ok(AcceptJoinLinkResponse {
            success: true,
            budget_id,
        })
    }

    /// Stores the name a member joined with on their participant row. Members from another
    /// workspace are not in the budget org's user list, so listing participants cannot enrich
    /// them and they would show as "Anonymous". Best effort: a failure only loses the name.
    async fn remember_member_name(&self, budget_id: &str, user_id: &str, display_name: &str) {
        let name = display_name.trim();
        if name.is_empty() {
            return;
        }
        self.ensure_member_participant_row(budget_id, user_id).await;
        if let Err(e) = self
            .repo
            .upsert_member_display_names(budget_id, &[(user_id.to_string(), name.to_string())])
            .await
        {
            tracing::warn!(error = ?e, budget_id, user_id, "could not store the member's name");
        }
    }

    // -----------------------------------------------------------------------
    // Guest participant lifecycle (account-free, join-by-link)
    // -----------------------------------------------------------------------

    /// Resolve the caller's participant id from request metadata.
    ///
    /// Two paths are supported and unified here:
    /// 1. **Member** — gateway sets `x-user-id` after validating the JWT.
    ///    Returned verbatim.
    /// 2. **Guest** — gateway forwards `x-session-token` (from
    ///    `Authorization: SharingSession …`). Hash it with SHA-256 and look
    ///    up the active guest row; return its `user_id` (the `g_<uuid>`).
    ///
    /// Handlers should call this instead of `validate::user_id_from_metadata`
    /// so that RPCs are reachable by both members and guests. Returns
    /// `unauthenticated` if neither header is present.
    pub async fn participant_id_from_metadata(
        &self,
        meta: &tonic::metadata::MetadataMap,
    ) -> Result<String, Status> {
        if let Some(uid) = meta
            .get("x-user-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            return Ok(uid.to_string());
        }
        if let Some(token) = meta
            .get("x-session-token")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            let hash = sha256_hex(token);
            let budget_id = meta
                .get("x-budget-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let participant = if !budget_id.is_empty() {
                self.repo
                    .find_guest_by_token(budget_id, &hash)
                    .await
                    .map_err(Self::internal)?
            } else {
                // No budget hint — search by hash alone. Acceptable fallback
                // since hashes are globally unique within the service.
                let candidates = self
                    .repo
                    .list_active_guests_by_hash(&hash)
                    .await
                    .map_err(Self::internal)?;
                candidates.into_iter().next()
            };
            return participant
                .and_then(|p| p.user_id)
                .ok_or_else(|| Status::unauthenticated("Invalid or revoked session token"));
        }
        Err(Status::unauthenticated(
            "Missing x-user-id or x-session-token metadata",
        ))
    }

    /// Mint a new session token for a guest and return (token, display_name,
    /// participant_id). The token is returned exactly once and never stored
    /// — only its SHA-256 hash lives in the DB. The caller (handler) is
    /// expected to forward the raw token to the frontend for storage in
    /// localStorage.
    pub async fn join_as_guest(
        &self,
        join_token: &str,
        display_name: &str,
    ) -> Result<(String, String, String, String, i32), Status> {
        // Validate display name
        let name = display_name.trim();
        if name.len() < 2 || name.len() > 60 {
            return Err(Status::invalid_argument(
                "display_name must be 2-60 characters",
            ));
        }

        // Look up the join link (must be unexpired)
        let (budget_id, org_id, _created_by) = self
            .repo
            .get_join_link_with_creator(join_token)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Join link not found or expired"))?;

        // Joining is a write on the budget — an archived budget rejects
        // it before a guest row is created or a session rotated.
        self.assert_writable(&budget_id).await?;

        // Idempotency: if the user is already a member, return success
        // without re-adding.
        // (For now, members and guests use the same column; we check
        // for an active guest row with this exact display_name, since
        // guests don't have a stable user_id we can dedupe on.)
        if let Some(existing) = self
            .repo
            .list_participants(&budget_id)
            .await
            .map_err(Self::internal)?
            .into_iter()
            .find(|p| {
                p.participant_kind == "guest"
                    && p.display_name.eq_ignore_ascii_case(name)
                    && p.revoked_at.is_none()
            })
        {
            // Re-join: rotate the session token only — keep the existing
            // user_id (g_<uuid>) so historical references in expense
            // legs, settlement confirmations, and activity log stay valid.
            let new_token = random_string(48);
            let new_hash = sha256_hex(&new_token);
            // Reuse the existing g_<uuid>; fall back to a fresh id only if
            // the legacy row somehow has no user_id (shouldn't happen in
            // practice since guest rows always carry one).
            let existing_guest_id = existing
                .user_id
                .clone()
                .unwrap_or_else(|| format!("g_{}", uuid_v4()));
            self.repo
                .rotate_guest_session(&existing.id, &existing_guest_id, &new_hash)
                .await
                .map_err(Self::internal)?;
            return Ok((
                new_token,
                name.to_string(),
                existing_guest_id,
                budget_id,
                crate::pb::service::sharing::ParticipantKind::Guest as i32,
            ));
        }

        // New guest: create a row
        let session_token = random_string(48);
        let session_hash = sha256_hex(&session_token);
        let guest_id = format!("g_{}", uuid_v4());

        self.repo
            .create_guest_participant(
                &budget_id,
                &guest_id,
                name,
                &session_hash,
                &org_id.unwrap_or_default(),
            )
            .await
            .map_err(Self::internal)?;

        tracing::info!("Guest '{name}' joined budget {budget_id} via link (id={guest_id})");
        // Best-effort activity log for the new guest joining.
        let _ = self
            .repo
            .record_activity(
                &budget_id,
                &guest_id,
                name,
                "participant.joined",
                "participant",
                &guest_id,
                "{}",
                chrono::Utc::now().timestamp(),
            )
            .await;

        Ok((
            session_token,
            name.to_string(),
            guest_id,
            budget_id,
            crate::pb::service::sharing::ParticipantKind::Guest as i32,
        ))
    }

    /// Look up the participant from a hashed session token. Returns None
    /// if the token doesn't match any active guest.
    pub async fn participant_from_guest_token(
        &self,
        budget_id: &str,
        session_token: &str,
    ) -> Result<Option<ParticipantContext>, Status> {
        let hash = sha256_hex(session_token);
        let row = self
            .repo
            .find_guest_by_token(budget_id, &hash)
            .await
            .map_err(Self::internal)?;
        if let Some(p) = row {
            // Best-effort last_seen update (rate-limited at the handler
            // level so we don't hit the DB on every call).
            let _ = self.repo.touch_last_seen(&p.id).await;
            Ok(Some(ParticipantContext {
                participant_id: p.user_id.unwrap_or_default(),
                display_name: p.display_name,
                is_guest: true,
                budget_role: BudgetRole::Contributor,
            }))
        } else {
            Ok(None)
        }
    }

    /// Idempotent upsert of a member participant. Called by the handler
    /// when a Normal User's JWT is used to call a sharing RPC. We make
    /// sure the sharing_participants row exists so balance/expense
    /// queries have a stable participant_id.
    pub async fn upsert_member(
        &self,
        budget_id: &str,
        user_id: &str,
        display_name: &str,
    ) -> Result<ParticipantContext, Status> {
        // Writing a participant row on an archived budget is not allowed.
        self.assert_writable(budget_id).await?;
        let org_id = {
            let mut bc = self.budget_client.lock().await;
            match bc.get_budget_org_id(user_id, budget_id).await {
                Ok(Some(o)) => o,
                Ok(None) => {
                    return Err(Status::internal("budget has no org_id"));
                }
                Err(e) => {
                    return Err(e);
                }
            }
        };
        let p = self
            .repo
            .upsert_member_participant(budget_id, user_id, display_name, &org_id)
            .await
            .map_err(Self::internal)?;
        Ok(ParticipantContext {
            participant_id: p.user_id.unwrap_or_default(),
            display_name: p.display_name,
            is_guest: false,
            budget_role: BudgetRole::Contributor, // updated below by handler if needed
        })
    }

    pub async fn list_active_participants(
        &self,
        budget_id: &str,
    ) -> Result<Vec<(String, String, bool)>, Status> {
        // Returns Vec<(participant_id, display_name, is_guest)>
        let rows = self
            .repo
            .list_participants(budget_id)
            .await
            .map_err(Self::internal)?;
        Ok(rows
            .into_iter()
            .map(|p| {
                let is_guest = p.participant_kind == "guest";
                (p.user_id.unwrap_or_default(), p.display_name, is_guest)
            })
            .collect())
    }

    // -----------------------------------------------------------------------
    // Settlement confirmations (mark-as-settled)
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn mark_settled(
        &self,
        user_id: &str,
        budget_id: &str,
        from_participant_id: &str,
        to_participant_id: &str,
        amount: i64,
        settled_at: &str,
        note: Option<&str>,
    ) -> Result<SettlementConfirmation, Status> {
        self.assert_contributor(budget_id, user_id).await?;
        self.assert_writable(budget_id).await?;
        if amount <= 0 {
            return Err(Status::invalid_argument("Settlement amount must be > 0"));
        }
        if from_participant_id == to_participant_id {
            return Err(Status::invalid_argument(
                "from_participant_id and to_participant_id must differ",
            ));
        }

        // Idempotency: if an identical confirmation exists, return it
        // instead of duplicating.
        if let Some(existing) = self
            .repo
            .find_duplicate_confirmation(
                budget_id,
                from_participant_id,
                to_participant_id,
                amount,
                settled_at,
            )
            .await
            .map_err(Self::internal)?
        {
            return Ok(existing);
        }

        let id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().timestamp();
        self.repo
            .create_payment(
                &id,
                budget_id,
                from_participant_id,
                to_participant_id,
                amount,
                settled_at,
                note,
                user_id,
                now,
            )
            .await
            .map_err(Self::internal)?;

        // Best-effort activity log for the new settlement.
        let _ = self
            .repo
            .record_activity(
                budget_id,
                user_id,
                from_participant_id,
                "settlement.marked",
                "settlement",
                &id,
                &serde_json::json!({ "amount": amount, "to": to_participant_id }).to_string(),
                chrono::Utc::now().timestamp(),
            )
            .await;

        if let Some(n) = &self.notifier {
            let parties =
                crate::manager::notifier::member_ids([from_participant_id, to_participant_id]);
            let name = self.actor_name(budget_id, user_id).await;
            n.send(crate::manager::notifier::settlement_marked_event(
                budget_id, &id, user_id, &name, parties, amount,
            ))
            .await;
        }

        Ok(SettlementConfirmation {
            id,
            budget_id: budget_id.to_string(),
            from_participant_id: from_participant_id.to_string(),
            to_participant_id: to_participant_id.to_string(),
            amount,
            settled_at: settled_at.to_string(),
            note: note.unwrap_or("").to_string(),
            settled_by_participant_id: user_id.to_string(),
            created_at: now,
        })
    }

    pub async fn list_payments(
        &self,
        user_id: &str,
        budget_id: &str,
    ) -> Result<Vec<SettlementConfirmation>, Status> {
        self.assert_member(budget_id, user_id).await?;
        let rows = self
            .repo
            .list_confirmations(budget_id)
            .await
            .map_err(Self::internal)?;
        Ok(rows
            .into_iter()
            .map(
                |(id, budget_id, from, to, amount, settled_at, note, settled_by, created_at)| {
                    SettlementConfirmation {
                        id,
                        budget_id,
                        from_participant_id: from,
                        to_participant_id: to,
                        amount,
                        settled_at,
                        note: note.unwrap_or_default(),
                        settled_by_participant_id: settled_by,
                        created_at,
                    }
                },
            )
            .collect())
    }

    pub async fn delete_payment(&self, user_id: &str, confirmation_id: &str) -> Result<(), Status> {
        // Only the confirmation creator OR a budget owner can delete.
        let confirmation = self
            .repo
            .get_confirmation(confirmation_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Settlement confirmation not found"))?;
        // Deleting a settlement is a write on the budget — archived
        // budgets reject it.
        self.assert_writable(&confirmation.budget_id).await?;
        let is_creator = confirmation.settled_by_participant_id == user_id;
        let is_owner = matches!(
            self.budget_client
                .lock()
                .await
                .check_role(user_id, &confirmation.budget_id)
                .await?,
            BudgetRole::Owner
        );
        if !is_creator && !is_owner {
            return Err(Status::permission_denied(
                "Only the confirmation creator or a budget owner can delete this",
            ));
        }
        self.repo
            .delete_confirmation(confirmation_id)
            .await
            .map_err(Self::internal)
    }
}

// =====================================================================
// Phase 4 placeholder methods. These exist so the gRPC handlers can
// reference them; the real implementations land in Phase 4 (Bead 4.2,
// 4.3, etc.). Each is gated to return UNIMPLEMENTED.
// =====================================================================

impl SharingBiz {
    // -----------------------------------------------------------------------
    // Per-expense comments (Phase 4 implementation)
    // -----------------------------------------------------------------------

    pub async fn add_comment(
        &self,
        user_id: &str,
        expense_id: &str,
        body: &str,
    ) -> Result<crate::pb::service::sharing::ExpenseComment, Status> {
        // Look up the budget to assert_member; only members and the
        // expense's author can comment.
        let budget_id = self
            .repo
            .get_expense_budget_id(expense_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Expense not found"))?;
        self.assert_member(&budget_id, user_id).await?;
        self.assert_writable(&budget_id).await?;

        // Look up the display name from the participant row (members or
        // guests). Fall back to the user_id if not found.
        let display_name = self
            .find_participant_display_name(&budget_id, user_id)
            .await?
            .unwrap_or_else(|| user_id.to_string());

        let now = chrono::Utc::now().timestamp();
        let comment = self
            .repo
            .create_comment(expense_id, user_id, &display_name, body, now)
            .await
            .map_err(Self::internal)?;

        // Best-effort activity log
        let _ = self
            .repo
            .record_activity(
                &budget_id,
                user_id,
                &display_name,
                "comment.added",
                "comment",
                &comment.id,
                "{}",
                now,
            )
            .await;

        if let Some(n) = &self.notifier {
            if let (Ok(exp), Ok(legs)) = (
                self.repo.get_expense(expense_id).await,
                self.repo.get_legs(expense_id).await,
            ) {
                let recipients = crate::manager::notifier::member_ids(
                    [exp.created_by.as_str(), exp.paid_by.as_str()]
                        .into_iter()
                        .chain(legs.iter().map(|l| l.user_id.as_str())),
                );
                n.send(crate::manager::notifier::comment_added_event(
                    &budget_id,
                    expense_id,
                    user_id,
                    &display_name,
                    recipients,
                    body,
                ))
                .await;
            }
        }

        Ok(comment)
    }

    pub async fn list_comments(
        &self,
        user_id: &str,
        expense_id: &str,
    ) -> Result<Vec<crate::pb::service::sharing::ExpenseComment>, Status> {
        // Auth: caller must be a member of the budget the expense
        // belongs to.
        let budget_id = self
            .repo
            .get_expense_budget_id(expense_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Expense not found"))?;
        self.assert_member(&budget_id, user_id).await?;

        self.repo
            .list_comments(expense_id)
            .await
            .map_err(Self::internal)
    }

    pub async fn delete_comment(&self, user_id: &str, comment_id: &str) -> Result<(), Status> {
        // Look up the comment to get the author + expense budget.
        let (author, expense_id) = self
            .repo
            .find_comment(comment_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Comment not found"))?;

        // The comment lives on an expense — resolve its budget once and
        // reuse it for the archive guard and the owner check.
        let budget_id = self
            .repo
            .get_expense_budget_id(&expense_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("Expense not found"))?;

        // Deleting a comment is a write on the budget — archived budgets
        // reject it.
        self.assert_writable(&budget_id).await?;

        // Auth: only the author or a budget Owner can delete.
        if author != user_id {
            let role = self
                .budget_client
                .lock()
                .await
                .check_role(user_id, &budget_id)
                .await?;
            if !matches!(role, BudgetRole::Owner) {
                return Err(Status::permission_denied(
                    "Only the comment author or a budget owner can delete this",
                ));
            }
        }
        self.repo
            .delete_comment(comment_id)
            .await
            .map_err(Self::internal)?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Activity log (Phase 4 implementation)
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn list_activity(
        &self,
        user_id: &str,
        budget_id: &str,
        since_unix: i64,
        limit: i32,
        date_from_unix: i64,
        date_to_unix: i64,
        actor_user_id: &str,
        action: &str,
        bearer: &str,
    ) -> Result<Vec<crate::pb::service::sharing::ActivityLogEntry>, Status> {
        self.assert_member(budget_id, user_id).await?;
        let mut entries = self
            .repo
            .list_activity(
                budget_id,
                since_unix,
                limit,
                date_from_unix,
                date_to_unix,
                actor_user_id,
                action,
            )
            .await
            .map_err(Self::internal)?;

        // The activity log is written with `actor_display_name =
        // actor_participant_id` (a UUID) for member actions because the
        // sharing service has no user table to look up the real name
        // (it lives in the identity DB). To prevent end-users from
        // seeing raw UUIDs in the Activity panel, we look up the real
        // display name on every read — same pattern as
        // `list_participants_typed`. Guest actor ids (`g_<uuid>`)
        // aren't in identity, so for those we keep the existing
        // value (it's the guest's typed-in name from `join_as_guest`).
        if entries.is_empty() {
            return Ok(entries);
        }

        let org_id = {
            let mut bc = self.budget_client.lock().await;
            match bc.get_budget_org_id(user_id, budget_id).await {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!(
                        "get_budget_org_id (list_activity) failed for budget {}: {} — falling back to DB-only entries",
                        budget_id,
                        e
                    );
                    None
                }
            }
        };

        let org_users = if let Some(org_id) = org_id {
            let mut ic = self.identity_client.lock().await;
            match ic.list_org_users(bearer, &org_id).await {
                Ok(u) => u,
                Err(e) => {
                    tracing::warn!(
                        "list_org_users (list_activity) failed for org {}: {} — falling back to DB-only entries",
                        org_id,
                        e
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        let by_user: std::collections::HashMap<String, client::OrgUserInfo> = org_users
            .into_iter()
            .filter(|u| !u.user_id.is_empty())
            .map(|u| (u.user_id.clone(), u))
            .collect();

        for entry in entries.iter_mut() {
            // Skip guests — `actor_participant_id` starts with "g_"
            // for them, and their display_name is the typed-in name
            // we already wrote at join time.
            if entry.actor_participant_id.starts_with("g_") {
                continue;
            }
            if let Some(u) = by_user.get(&entry.actor_participant_id) {
                if !u.display_name.is_empty() {
                    entry.actor_display_name = u.display_name.clone();
                }
            }
        }

        Ok(entries)
    }

    /// Helper: look up a participant's display name in this budget
    /// (member row first, then guest by exact user_id match). Returns
    /// None if the user has no participant row (caller falls back to
    /// the bare user_id).
    async fn find_participant_display_name(
        &self,
        budget_id: &str,
        user_id: &str,
    ) -> Result<Option<String>, Status> {
        let row = self
            .repo
            .list_participants(budget_id)
            .await
            .map_err(Self::internal)?;
        Ok(row
            .into_iter()
            .find(|p| p.user_id.as_deref() == Some(user_id))
            .map(|p| p.display_name))
    }

    // -----------------------------------------------------------------------
    // Participants (typed)
    // -----------------------------------------------------------------------

    pub async fn list_participants_typed(
        &self,
        budget_id: &str,
        caller_user_id: &str,
        bearer: &str,
    ) -> Result<Vec<crate::pb::service::sharing::ParticipantInfo>, Status> {
        // Any active participant can list participants — guests need
        // to know who else is in the budget. Owner-only restrictions
        // would block legitimate UI flows like the activity log.
        let rows = self
            .repo
            .list_participants(budget_id)
            .await
            .map_err(Self::internal)?;

        // Enrich member participants' display_name / email / avatar
        // with live identity data, because `sharing_participants`
        // is written with empty display_name when the row is created
        // lazily by `ensure_member_participant_row`. We can't join
        // across the sharing DB and identity's `users` table, so we
        // call identity.ListOrgMembers via gRPC instead.
        //
        // For guests, org_id is stored in their own participant row
        // (written at join time from the join link). For members, we
        // call the budget service to look it up.
        let org_id = if caller_user_id.starts_with("g_") {
            // Guest: org_id is in caller's own participant row.
            rows.iter()
                .find(|p| p.user_id.as_deref() == Some(caller_user_id))
                .and_then(|p| p.org_id.clone())
        } else {
            // Member: look up via budget service.
            let mut bc = self.budget_client.lock().await;
            match bc.get_budget_org_id(caller_user_id, budget_id).await {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!(
                        "get_budget_org_id failed for budget {}: {} — falling back to DB-only participants",
                        budget_id,
                        e
                    );
                    None
                }
            }
        };

        let org_users = if let Some(org_id) = org_id {
            let mut ic = self.identity_client.lock().await;
            match ic.list_org_users(bearer, &org_id).await {
                Ok(u) => u,
                Err(e) => {
                    tracing::warn!(
                        "list_org_users (sharing) failed for org {}: {} — falling back to DB-only participants",
                        org_id,
                        e
                    );
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        let by_user: std::collections::HashMap<String, client::OrgUserInfo> = org_users
            .into_iter()
            .filter(|u| !u.user_id.is_empty())
            .map(|u| (u.user_id.clone(), u))
            .collect();

        // Best-effort write-back: store enriched display names in member rows
        // so guests can read them without calling identity.
        let member_updates: Vec<(String, String)> = by_user
            .iter()
            .filter(|(_, u)| !u.display_name.is_empty())
            .map(|(uid, u)| (uid.clone(), u.display_name.clone()))
            .collect();
        if !member_updates.is_empty() {
            // Fire-and-forget: stale data is fine, fresh reads will fix it.
            let _ = self
                .repo
                .upsert_member_display_names(budget_id, &member_updates)
                .await;
        }

        Ok(rows
            .into_iter()
            .map(|row| {
                let user_id = row.user_id.clone().unwrap_or_default();
                let enriched = by_user.get(&user_id).cloned();
                map_participant_with(row, enriched.as_ref())
            })
            .collect())
    }

    pub async fn revoke_participant(
        &self,
        user_id: &str,
        budget_id: &str,
        participant_id: &str,
    ) -> Result<bool, Status> {
        // Revoking is a write on the budget — archived budgets reject it.
        self.assert_writable(budget_id).await?;
        // Only the parent-budget Owner can revoke. Use the budget
        // service to check the caller's role.
        let role = self
            .budget_client
            .lock()
            .await
            .check_role(user_id, budget_id)
            .await?;
        if role != BudgetRole::Owner {
            return Err(Status::permission_denied(
                "only the parent-budget Owner can revoke participants",
            ));
        }
        let updated = self
            .repo
            .revoke_participant(budget_id, participant_id)
            .await
            .map_err(Self::internal)?;
        Ok(updated)
    }

    // -----------------------------------------------------------------------
    // Transfer ownership
    // -----------------------------------------------------------------------

    /// Transfer budget ownership to another member. Only the current
    /// owner can call this. The transfer is done in two steps:
    /// 1. Demote the current owner to Contributor
    /// 2. Promote the target user to Owner
    pub async fn transfer_ownership(
        &self,
        caller_id: &str,
        budget_id: &str,
        to_user_id: &str,
    ) -> Result<crate::pb::service::sharing::Participant, Status> {
        // Transferring ownership mutates the budget — archived budgets
        // reject it before any member role is changed.
        self.assert_writable(budget_id).await?;
        // Gate: caller must be the current owner
        let caller_role = self
            .budget_client
            .lock()
            .await
            .check_role(caller_id, budget_id)
            .await?;
        if caller_role != BudgetRole::Owner {
            return Err(Status::permission_denied(
                "only the budget owner can transfer ownership",
            ));
        }

        // Can't transfer to self
        if caller_id == to_user_id {
            return Err(Status::invalid_argument(
                "cannot transfer ownership to yourself",
            ));
        }

        // Verify target is a member of the budget
        let target_role = self
            .budget_client
            .lock()
            .await
            .check_role(to_user_id, budget_id)
            .await?;
        if target_role == BudgetRole::Unspecified {
            return Err(Status::invalid_argument(
                "target user is not a member of this budget",
            ));
        }

        let mut bc = self.budget_client.lock().await;

        // Step 1: Demote current owner to Contributor
        bc.update_budget_member_role(caller_id, budget_id, caller_id, BudgetRole::Contributor)
            .await
            .map_err(|e| Self::internal(format!("failed to demote owner: {e}")))?;

        // Step 2: Promote target to Owner
        let updated_member = bc
            .update_budget_member_role(caller_id, budget_id, to_user_id, BudgetRole::Owner)
            .await
            .map_err(|e| Self::internal(format!("failed to promote new owner: {e}")))?;

        // Return the updated participant record
        Ok(crate::pb::service::sharing::Participant {
            user_id: to_user_id.to_string(),
            display_name: updated_member.display_name,
            email: updated_member.email,
            net_balance: 0,
        })
    }

    // -----------------------------------------------------------------------
    // Update member role
    // -----------------------------------------------------------------------

    /// Update a participant's role within a budget. Only the owner
    /// can call this.
    pub async fn update_member_role(
        &self,
        caller_id: &str,
        budget_id: &str,
        participant_id: &str,
        role: &str,
    ) -> Result<crate::pb::service::sharing::Participant, Status> {
        // Changing a role mutates the budget — archived budgets reject it.
        self.assert_writable(budget_id).await?;
        // Gate: caller must be the current owner
        let caller_role = self
            .budget_client
            .lock()
            .await
            .check_role(caller_id, budget_id)
            .await?;
        if caller_role != BudgetRole::Owner {
            return Err(Status::permission_denied(
                "only the budget owner can change member roles",
            ));
        }

        // Parse the role string to BudgetRole
        let budget_role = match role.to_uppercase().as_str() {
            "ADMIN" => BudgetRole::Manager,
            "MEMBER" => BudgetRole::Contributor,
            "VIEWER" => BudgetRole::Viewer,
            _ => {
                return Err(Status::invalid_argument(
                    "role must be ADMIN, MEMBER, or VIEWER",
                ))
            }
        };

        // Look up the participant to get their user_id
        let participant = self
            .repo
            .find_participant_by_id(participant_id)
            .await
            .map_err(Self::internal)?
            .ok_or_else(|| Status::not_found("participant not found"))?;

        let target_user_id = participant.user_id.unwrap_or_default();
        if target_user_id.is_empty() {
            return Err(Status::invalid_argument(
                "participant has no associated user_id",
            ));
        }

        // Can't change own role
        if caller_id == target_user_id {
            return Err(Status::invalid_argument("cannot change your own role"));
        }

        let mut bc = self.budget_client.lock().await;

        // Call budget service to update the role
        let updated_member = bc
            .update_budget_member_role(caller_id, budget_id, &target_user_id, budget_role)
            .await
            .map_err(|e| Self::internal(format!("failed to update role: {e}")))?;

        Ok(crate::pb::service::sharing::Participant {
            user_id: target_user_id,
            display_name: updated_member.display_name,
            email: updated_member.email,
            net_balance: 0,
        })
    }

    // -----------------------------------------------------------------------
    // Leave budget (self-remove)
    // -----------------------------------------------------------------------

    /// Leave a budget (self-removes the calling user). Both members
    /// and guests can call this. For members, this also removes them
    /// from the underlying budget via the budget service.
    pub async fn leave_budget(
        &self,
        caller_id: &str,
        budget_id: &str,
        is_guest: bool,
    ) -> Result<(), Status> {
        // Leaving mutates the budget (member removed / participant
        // revoked) — archived budgets reject it.
        self.assert_writable(budget_id).await?;
        self.assert_member(budget_id, caller_id).await?;

        if is_guest {
            // Guests: revoke the guest participant row (no budget service call needed)
            let participant = self
                .repo
                .find_guest_by_budget_and_user(budget_id, caller_id)
                .await
                .map_err(Self::internal)?
                .ok_or_else(|| Status::not_found("guest participant not found"))?;
            self.repo
                .revoke_participant(budget_id, &participant.id)
                .await
                .map_err(Self::internal)?;
        } else {
            // Members: remove from budget service (system_actor=true bypasses
            // the "only owner can remove members" check since the member
            // is voluntarily leaving)
            let mut bc = self.budget_client.lock().await;
            bc.remove_budget_member(caller_id, budget_id, caller_id, true)
                .await
                .map_err(|e| Self::internal(format!("failed to leave budget: {e}")))?;

            // Also revoke in the sharing service
            let participant = self
                .repo
                .find_member_participant(budget_id, caller_id)
                .await
                .map_err(Self::internal)?
                .ok_or_else(|| Status::not_found("member participant not found"))?;
            self.repo
                .revoke_participant(budget_id, &participant.id)
                .await
                .map_err(Self::internal)?;
        }

        // Best-effort activity log
        let display_name = self
            .find_participant_display_name(budget_id, caller_id)
            .await?
            .unwrap_or_else(|| caller_id.to_string());
        let _ = self
            .repo
            .record_activity(
                budget_id,
                caller_id,
                &display_name,
                "participant.left",
                "participant",
                caller_id,
                "{}",
                chrono::Utc::now().timestamp(),
            )
            .await;

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Join link preview
    // -----------------------------------------------------------------------

    pub async fn preview_join_link(
        &self,
        token: &str,
    ) -> Result<crate::pb::service::sharing::PreviewJoinLinkResponse, Status> {
        // Read the join link + count active members. Anything other
        // than "valid and unexpired" returns valid=false but still a
        // 200 response so the front-end can show a friendly error.
        let link = self
            .repo
            .get_join_link_budget_with_expires(token)
            .await
            .map_err(Self::internal)?;
        let Some((budget_id, expires_at, org_id)) = link else {
            return Ok(crate::pb::service::sharing::PreviewJoinLinkResponse {
                valid: false,
                ..Default::default()
            });
        };
        let participants = self
            .repo
            .list_participants(&budget_id)
            .await
            .map_err(Self::internal)?;
        let member_count = participants
            .iter()
            .filter(|p| p.participant_kind == "member")
            .count() as i32;
        Ok(crate::pb::service::sharing::PreviewJoinLinkResponse {
            budget_id,
            currency: "VND".to_string(),
            expires_at,
            member_count,
            valid: true,
            org_id: org_id.unwrap_or_default(),
        })
    }
}

#[allow(dead_code)]
fn map_participant(
    p: crate::converters::DbParticipant,
) -> crate::pb::service::sharing::ParticipantInfo {
    map_participant_with(p, None)
}

/// Convert a `sharing_participants` row into the proto, optionally
/// overriding `display_name` / `email` with the matched identity row
/// (only member rows; guests keep their own self-typed name).
pub fn map_participant_with(
    p: crate::converters::DbParticipant,
    override_info: Option<&client::OrgUserInfo>,
) -> crate::pb::service::sharing::ParticipantInfo {
    use crate::pb::service::sharing::ParticipantKind;
    let kind = match p.participant_kind.as_str() {
        "member" => ParticipantKind::Member,
        "guest" => ParticipantKind::Guest,
        _ => ParticipantKind::Unspecified,
    };
    // For members, prefer the live identity data. For guests, the
    // `display_name` they typed in the join form is authoritative.
    let display_name = match (&kind, override_info) {
        (ParticipantKind::Member, Some(o)) if !o.display_name.is_empty() => o.display_name.clone(),
        _ => p.display_name.clone(),
    };
    crate::pb::service::sharing::ParticipantInfo {
        participant_id: p.id,
        budget_id: p.budget_id,
        kind: kind as i32,
        display_name,
        joined_at: p.joined_at,
        last_seen_at: p.last_seen_at,
        revoked: p.revoked_at.is_some(),
        user_id: p.user_id.unwrap_or_default(),
    }
}
