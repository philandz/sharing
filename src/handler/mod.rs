use std::sync::Arc;
use tonic::{Request, Response, Status};

use crate::manager::biz::SharingBiz;
use crate::manager::validate;
use crate::pb::service::sharing::{
    sharing_service_server::SharingService, AcceptJoinLinkRequest, AcceptJoinLinkResponse,
    AddCommentRequest, AddCommentResponse, AddExpenseRequest, CalculateSettlementRequest,
    DeleteCommentRequest, DeleteCommentResponse, DeleteExpenseRequest, DeleteExpenseResponse,
    DeleteSettlementRequest, DeleteSettlementResponse, Expense, ExpenseListMeta,
    GenerateJoinLinkRequest, GetBalancesRequest, GetBalancesResponse, GetExpenseRequest,
    GetExpenseResponse, JoinAsGuestRequest, JoinAsGuestResponse, JoinLink, LeaveBudgetRequest,
    ListActivityRequest, ListActivityResponse, ListCommentsRequest, ListCommentsResponse,
    ListExpensesRequest, ListExpensesResponse, ListParticipantsRequest, ListParticipantsResponse,
    ListSettlementsRequest, ListSettlementsResponse, MarkSettledRequest, PreviewJoinLinkRequest,
    PreviewJoinLinkResponse, RevokeParticipantRequest, RevokeParticipantResponse,
    SetSharingStatusRequest, SetSharingStatusResponse, Settlement, SettlementConfirmation,
    SplitMethod, TransferOwnershipRequest, TransferOwnershipResponse, UpdateExpenseRequest,
    UpdateMemberRoleRequest, UpdateMemberRoleResponse,
};

pub struct SharingHandler {
    biz: Arc<SharingBiz>,
}

impl SharingHandler {
    pub fn new(biz: Arc<SharingBiz>) -> Self {
        Self { biz }
    }
}

type LegTuples = Vec<(String, i64, i64)>;

/// Map request legs/items into biz inputs. EQUAL passes only user ids;
/// WEIGHTED/PERCENTAGE carry weight; CUSTOM carries explicit amounts;
/// BY_ITEM passes items through.
///
/// A participant may appear in the leg list only once: a duplicated leg
/// makes the per-user split ambiguous and would double-count the leg in
/// the balance maths. Duplicates are rejected with INVALID_ARGUMENT.
fn build_legs_items(
    split_method: SplitMethod,
    req_legs: &[crate::pb::service::sharing::ExpenseLeg],
    req_items: &[crate::pb::service::sharing::ExpenseItem],
) -> Result<(LegTuples, Vec<crate::manager::biz::ByItemInput>), Status> {
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for leg in req_legs {
        if !seen.insert(leg.user_id.as_str()) {
            return Err(Status::invalid_argument(format!(
                "duplicate leg for participant {}",
                leg.user_id
            )));
        }
    }
    let legs: LegTuples = if split_method == SplitMethod::Equal && !req_legs.is_empty() {
        req_legs.iter().map(|l| (l.user_id.clone(), 0, 0)).collect()
    } else if matches!(
        split_method,
        SplitMethod::Weighted | SplitMethod::Percentage
    ) && !req_legs.is_empty()
    {
        req_legs
            .iter()
            .map(|l| (l.user_id.clone(), 0, l.weight))
            .collect()
    } else {
        req_legs
            .iter()
            .map(|l| (l.user_id.clone(), l.amount, 0))
            .collect()
    };
    let items = if split_method == SplitMethod::ByItem {
        req_items
            .iter()
            .map(|it| crate::manager::biz::ByItemInput {
                label: it.label.clone(),
                amount: it.amount,
                assignments: it
                    .assignments
                    .iter()
                    .map(|a| crate::manager::biz::ItemAssignmentInput {
                        user_id: a.user_id.clone(),
                        numerator: a.numerator,
                    })
                    .collect(),
            })
            .collect()
    } else {
        vec![]
    };
    Ok((legs, items))
}

#[tonic::async_trait]
impl SharingService for SharingHandler {
    async fn add_expense(
        &self,
        request: Request<AddExpenseRequest>,
    ) -> Result<Response<Expense>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        validate::non_empty("budget_id", &req.budget_id)?;
        // Guests have no identity user_id to pass as paid_by — default to their session user_id.
        let paid_by = if req.paid_by.is_empty() {
            user_id.clone()
        } else {
            req.paid_by
        };
        validate::non_empty("paid_by", &paid_by)?;
        validate::positive_amount(req.total_amount)?;
        validate::non_empty("expense_date", &req.expense_date)?;

        let split_method = SplitMethod::try_from(req.split_method).unwrap_or(SplitMethod::Equal);

        let (legs, items) = build_legs_items(split_method, &req.legs, &req.items)?;

        let cat_id = if req.category_id.is_empty() {
            None
        } else {
            Some(req.category_id.as_str())
        };

        let expense = self
            .biz
            .add_expense(
                &user_id,
                &req.budget_id,
                &paid_by,
                req.total_amount,
                &req.description,
                &req.expense_date,
                cat_id,
                split_method,
                legs,
                items,
            )
            .await?;
        Ok(Response::new(expense))
    }

    async fn update_expense(
        &self,
        request: Request<UpdateExpenseRequest>,
    ) -> Result<Response<Expense>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        validate::non_empty("expense_id", &req.expense_id)?;
        validate::non_empty("paid_by", &req.paid_by)?;
        validate::positive_amount(req.total_amount)?;
        validate::non_empty("expense_date", &req.expense_date)?;
        let split_method = SplitMethod::try_from(req.split_method).unwrap_or(SplitMethod::Equal);
        let (legs, items) = build_legs_items(split_method, &req.legs, &req.items)?;
        let cat_id = if req.category_id.is_empty() {
            None
        } else {
            Some(req.category_id.as_str())
        };
        let expense = self
            .biz
            .update_expense(
                &user_id,
                &req.expense_id,
                &req.paid_by,
                req.total_amount,
                &req.description,
                &req.expense_date,
                cat_id,
                split_method,
                legs,
                items,
            )
            .await?;
        Ok(Response::new(expense))
    }

    async fn archive_sharing_budget(
        &self,
        request: Request<SetSharingStatusRequest>,
    ) -> Result<Response<SetSharingStatusResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        validate::non_empty("budget_id", &req.budget_id)?;
        let status = self.biz.archive_budget(&user_id, &req.budget_id).await?;
        Ok(Response::new(SetSharingStatusResponse { status }))
    }

    async fn reopen_sharing_budget(
        &self,
        request: Request<SetSharingStatusRequest>,
    ) -> Result<Response<SetSharingStatusResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        validate::non_empty("budget_id", &req.budget_id)?;
        let status = self.biz.reopen_budget(&user_id, &req.budget_id).await?;
        Ok(Response::new(SetSharingStatusResponse { status }))
    }

    async fn get_expense(
        &self,
        request: Request<GetExpenseRequest>,
    ) -> Result<Response<GetExpenseResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let expense = self.biz.get_expense(&user_id, &req.expense_id).await?;
        Ok(Response::new(GetExpenseResponse {
            expense: Some(expense),
        }))
    }

    async fn list_expenses(
        &self,
        request: Request<ListExpensesRequest>,
    ) -> Result<Response<ListExpensesResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let filter = validate::expense_filter(&req)?;
        let (expenses, total, total_amount) = self
            .biz
            .list_expenses(&user_id, &req.budget_id, &filter)
            .await?;
        let meta = (filter.page_size > 0).then(|| ExpenseListMeta {
            page: filter.page,
            page_size: filter.page_size,
            total_pages: (((total as f64) / (filter.page_size as f64)).ceil() as i32).max(1),
            total_rows: total,
            total_amount,
        });
        Ok(Response::new(ListExpensesResponse { expenses, meta }))
    }

    async fn delete_expense(
        &self,
        request: Request<DeleteExpenseRequest>,
    ) -> Result<Response<DeleteExpenseResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        self.biz.delete_expense(&user_id, &req.expense_id).await?;
        Ok(Response::new(DeleteExpenseResponse { success: true }))
    }

    async fn calculate_settlement(
        &self,
        request: Request<CalculateSettlementRequest>,
    ) -> Result<Response<Settlement>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        // Bearer only needed for org member lookups — guests have no JWT.
        let bearer = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let req = request.into_inner();
        let settlement = self
            .biz
            .calculate_settlement(&user_id, &req.budget_id, &bearer)
            .await?;
        Ok(Response::new(settlement))
    }

    async fn generate_join_link(
        &self,
        request: Request<GenerateJoinLinkRequest>,
    ) -> Result<Response<JoinLink>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let link = self
            .biz
            .generate_join_link(&user_id, &req.budget_id)
            .await?;
        Ok(Response::new(link))
    }

    async fn accept_join_link(
        &self,
        request: Request<AcceptJoinLinkRequest>,
    ) -> Result<Response<AcceptJoinLinkResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        validate::non_empty("token", &req.token)?;
        let resp = self
            .biz
            .accept_join_link(&req.token, &user_id, &req.display_name)
            .await?;
        Ok(Response::new(resp))
    }

    async fn get_balances(
        &self,
        request: Request<GetBalancesRequest>,
    ) -> Result<Response<GetBalancesResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let balances = self.biz.get_balances(&user_id, &req.budget_id).await?;
        Ok(Response::new(GetBalancesResponse { balances }))
    }

    async fn mark_settled(
        &self,
        request: Request<MarkSettledRequest>,
    ) -> Result<Response<SettlementConfirmation>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let note = if req.note.is_empty() {
            None
        } else {
            Some(req.note.as_str())
        };
        let confirmation = self
            .biz
            .mark_settled(
                &user_id,
                &req.budget_id,
                &req.from_participant_id,
                &req.to_participant_id,
                req.amount,
                &req.settled_at,
                note,
            )
            .await?;
        Ok(Response::new(confirmation))
    }

    async fn list_settlements(
        &self,
        request: Request<ListSettlementsRequest>,
    ) -> Result<Response<ListSettlementsResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let confirmations = self.biz.list_payments(&user_id, &req.budget_id).await?;
        Ok(Response::new(ListSettlementsResponse { confirmations }))
    }

    async fn delete_settlement(
        &self,
        request: Request<DeleteSettlementRequest>,
    ) -> Result<Response<DeleteSettlementResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        self.biz
            .delete_payment(&user_id, &req.confirmation_id)
            .await?;
        Ok(Response::new(DeleteSettlementResponse { success: true }))
    }

    // -----------------------------------------------------------------------
    // Per-expense comments
    // -----------------------------------------------------------------------

    async fn add_comment(
        &self,
        request: Request<AddCommentRequest>,
    ) -> Result<Response<AddCommentResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let comment = self
            .biz
            .add_comment(&user_id, &req.expense_id, &req.body)
            .await?;
        Ok(Response::new(AddCommentResponse {
            comment: Some(comment),
        }))
    }

    async fn list_comments(
        &self,
        request: Request<ListCommentsRequest>,
    ) -> Result<Response<ListCommentsResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let comments = self.biz.list_comments(&user_id, &req.expense_id).await?;
        Ok(Response::new(ListCommentsResponse { comments }))
    }

    async fn delete_comment(
        &self,
        request: Request<DeleteCommentRequest>,
    ) -> Result<Response<DeleteCommentResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        self.biz.delete_comment(&user_id, &req.comment_id).await?;
        Ok(Response::new(DeleteCommentResponse { success: true }))
    }

    // -----------------------------------------------------------------------
    // Activity log
    // -----------------------------------------------------------------------

    async fn list_activity(
        &self,
        request: Request<ListActivityRequest>,
    ) -> Result<Response<ListActivityResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        // Bearer only needed for org member lookups — guests have no JWT.
        let bearer = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let req = request.into_inner();
        let entries = self
            .biz
            .list_activity(
                &user_id,
                &req.budget_id,
                req.since_unix,
                req.limit,
                req.date_from_unix,
                req.date_to_unix,
                &req.actor_user_id,
                &req.action,
                &bearer,
            )
            .await?;
        Ok(Response::new(ListActivityResponse { entries }))
    }

    // -----------------------------------------------------------------------
    // Participants
    // -----------------------------------------------------------------------

    async fn list_participants(
        &self,
        request: Request<ListParticipantsRequest>,
    ) -> Result<Response<ListParticipantsResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        // Bearer is only needed for members to look up identity org data.
        // Guests have no JWT — pass empty string; list_participants_typed
        // will gracefully fall back to DB-only display names.
        let bearer = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let req = request.into_inner();
        // Self-heal: ensure the caller has a sharing_participants row
        // so the members card includes them on first read, not just
        // after a write.
        self.biz
            .ensure_member_participant_row(&req.budget_id, &user_id)
            .await;
        let participants = self
            .biz
            .list_participants_typed(&req.budget_id, &user_id, &bearer)
            .await?;
        Ok(Response::new(ListParticipantsResponse { participants }))
    }

    async fn revoke_participant(
        &self,
        request: Request<RevokeParticipantRequest>,
    ) -> Result<Response<RevokeParticipantResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let ok = self
            .biz
            .revoke_participant(&user_id, &req.budget_id, &req.participant_id)
            .await?;
        Ok(Response::new(RevokeParticipantResponse { success: ok }))
    }

    async fn transfer_ownership(
        &self,
        request: Request<TransferOwnershipRequest>,
    ) -> Result<Response<TransferOwnershipResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let participant = self
            .biz
            .transfer_ownership(&user_id, &req.budget_id, &req.to_user_id)
            .await?;
        Ok(Response::new(TransferOwnershipResponse {
            participant: Some(participant),
        }))
    }

    async fn update_member_role(
        &self,
        request: Request<UpdateMemberRoleRequest>,
    ) -> Result<Response<UpdateMemberRoleResponse>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        let req = request.into_inner();
        let participant = self
            .biz
            .update_member_role(&user_id, &req.budget_id, &req.participant_id, &req.role)
            .await?;
        Ok(Response::new(UpdateMemberRoleResponse {
            participant: Some(participant),
        }))
    }

    async fn leave_budget(
        &self,
        request: Request<LeaveBudgetRequest>,
    ) -> Result<Response<()>, Status> {
        let user_id = self
            .biz
            .participant_id_from_metadata(request.metadata())
            .await?;
        // Determine if caller is a guest
        let is_guest = user_id.starts_with("g_");
        let req = request.into_inner();
        self.biz
            .leave_budget(&user_id, &req.budget_id, is_guest)
            .await?;
        Ok(Response::new(()))
    }

    // -----------------------------------------------------------------------
    // Join link (account-free guest path)
    // -----------------------------------------------------------------------

    async fn preview_join_link(
        &self,
        request: Request<PreviewJoinLinkRequest>,
    ) -> Result<Response<PreviewJoinLinkResponse>, Status> {
        // Public entry point — guests call this before they have any
        // session token, so do NOT require x-user-id / x-session-token.
        let _ = request.metadata();
        let req = request.into_inner();
        let preview = self.biz.preview_join_link(&req.token).await?;
        Ok(Response::new(preview))
    }

    async fn join_as_guest(
        &self,
        request: Request<JoinAsGuestRequest>,
    ) -> Result<Response<JoinAsGuestResponse>, Status> {
        // Same as preview — guests join here from the public link.
        let _ = request.metadata();
        let req = request.into_inner();
        let (session_token, display_name, participant_id, budget_id, kind) = self
            .biz
            .join_as_guest(&req.token, &req.display_name)
            .await?;
        Ok(Response::new(JoinAsGuestResponse {
            session_token,
            participant_id,
            budget_id,
            display_name,
            kind,
        }))
    }
}

// Helper to map a sharing error to a tonic Status for the handler body.
#[allow(dead_code)]
impl SharingHandler {
    /// Internal failures are logged server-side; the client only gets a
    /// generic message (the gateway copies the status message verbatim
    /// into the HTTP error body).
    fn internal(e: impl ToString) -> Status {
        let detail = e.to_string();
        tracing::error!(error = %detail, "sharing handler internal error");
        Status::internal("Internal server error")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leg(user_id: &str, amount: i64) -> crate::pb::service::sharing::ExpenseLeg {
        crate::pb::service::sharing::ExpenseLeg {
            user_id: user_id.to_string(),
            amount,
            weight: 0,
            share: 0,
        }
    }

    #[test]
    fn build_legs_items_accepts_distinct_participants() {
        let legs = vec![leg("a", 100), leg("b", 100)];
        let (out, _) = build_legs_items(SplitMethod::Equal, &legs, &[]).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, "a");
    }

    #[test]
    fn build_legs_items_rejects_duplicate_participant() {
        let legs = vec![leg("a", 100), leg("a", 100)];
        let err = build_legs_items(SplitMethod::Equal, &legs, &[]).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn build_legs_items_rejects_duplicate_participant_for_custom_split() {
        let legs = vec![leg("a", 100), leg("a", 50)];
        let err = build_legs_items(SplitMethod::Custom, &legs, &[]).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }
}
