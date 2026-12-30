use super::{AdminCaller, AdminReader, Caller, Input, PlannerCaller, Reader, Reply};
use axum::extract::Path;
use pm_domain::projects::{
    Binding, Claim, DispatchGuard, NewKnowledgeEntry, NewWork, ProjectAction, ProjectVisibility,
    Review, SettlementEvent, Submission,
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateProject {
    project_id: String,
    title: String,
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    visibility: ProjectVisibility,
}

pub(super) async fn create_project(
    PlannerCaller(c): PlannerCaller,
    Input(input): Input<CreateProject>,
) -> Reply {
    c.run(
        &input.project_id,
        ProjectAction::Create {
            title: input.title,
            members: input.members,
            visibility: input.visibility,
        },
    )
    .await
}
pub(super) async fn project(Reader(c): Reader, Path(p): Path<String>) -> Reply {
    c.run(&p, ProjectAction::Inspect).await
}
pub(super) async fn bind(
    PlannerCaller(c): PlannerCaller,
    Path((p, b)): Path<(String, String)>,
    Input(input): Input<Binding>,
) -> Reply {
    c.run(&p, ProjectAction::Bind(b, input)).await
}
pub(super) async fn create_work(
    PlannerCaller(c): PlannerCaller,
    Path(p): Path<String>,
    Input(input): Input<NewWork>,
) -> Reply {
    c.run(&p, ProjectAction::CreateWork(input)).await
}
pub(super) async fn work(Reader(c): Reader, Path((p, w)): Path<(String, String)>) -> Reply {
    c.run(&p, ProjectAction::Work(w)).await
}
pub(super) async fn claim(
    c: Caller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<Claim>,
) -> Reply {
    c.run(&p, ProjectAction::Claim(w, input)).await
}
pub(super) async fn dispatch_guard(
    c: Caller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<DispatchGuard>,
) -> Reply {
    c.run(&p, ProjectAction::DispatchGuard(w, input)).await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReleaseGuard {
    guard_id: String,
}
pub(super) async fn release_dispatch_guard(
    c: Caller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<ReleaseGuard>,
) -> Reply {
    c.run(&p, ProjectAction::ReleaseDispatchGuard(w, input.guard_id))
        .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ForceReleaseGuard {
    #[serde(default)]
    guard_id: Option<String>,
    reason: String,
}
pub(super) async fn force_release_dispatch_guard(
    AdminCaller(c): AdminCaller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<ForceReleaseGuard>,
) -> Reply {
    c.run(
        &p,
        ProjectAction::ForceReleaseDispatchGuard {
            work_id: w,
            guard_id: input.guard_id,
            reason: input.reason,
        },
    )
    .await
}
pub(super) async fn submit(
    c: Caller,
    Path((p, w)): Path<(String, String)>,
    Input(input): Input<Submission>,
) -> Reply {
    c.run(&p, ProjectAction::Submit(w, input)).await
}
pub(super) async fn delivery(Reader(c): Reader, Path((p, d)): Path<(String, String)>) -> Reply {
    c.run(&p, ProjectAction::Delivery(d)).await
}
pub(super) async fn review(
    PlannerCaller(c): PlannerCaller,
    Path((p, d)): Path<(String, String)>,
    Input(input): Input<Review>,
) -> Reply {
    c.run(&p, ProjectAction::Review(d, input)).await
}

pub(super) async fn knowledge_entry(
    Reader(c): Reader,
    Path((p, entry)): Path<(String, String)>,
) -> Reply {
    c.run(&p, ProjectAction::Knowledge(entry)).await
}

pub(super) async fn record_knowledge(
    PlannerCaller(c): PlannerCaller,
    Path(p): Path<String>,
    Input(input): Input<NewKnowledgeEntry>,
) -> Reply {
    c.run(&p, ProjectAction::RecordKnowledge(input)).await
}

pub(super) async fn roster(AdminReader(c): AdminReader, Path(p): Path<String>) -> Reply {
    c.run(&p, ProjectAction::Roster).await
}

pub(super) async fn record_settlement(
    AdminCaller(c): AdminCaller,
    Path(p): Path<String>,
    Input(input): Input<SettlementEvent>,
) -> Reply {
    c.run(&p, ProjectAction::RecordSettlement(input)).await
}
