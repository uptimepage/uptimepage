//! The write tools: scope-gated, elicitation-confirmed and audited.
//!
//! Each is a thin wrapper: build the audit args, run the inner body, then
//! [`McpServer::finish`] writes exactly one audit row for the outcome — so
//! EVERY path (insufficient scope, declined, bad input, not-found, error,
//! success) is recorded, not just the happy path. The bodies themselves live
//! in the per-resource modules beside this one.

use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use serde_json::json;

use crate::mcp::auth::McpAuth;
use crate::mcp::error::McpToolError;
use crate::mcp::schema::{
    AddComponentsArgs, CheckRunResult, ComponentUpdated, ComponentsAdded, CreateMaintenanceArgs,
    CreateMonitorArgs, CreateMonitorsArgs, CreateStatusPageArgs, IncidentActionArgs,
    IncidentActionResult, IncidentIdArg, IncidentUpdatePosted, IncidentVisibilityResult,
    MaintenanceIdArg, MaintenanceUpdateResult, MaintenanceWindowView, ManualStateSet,
    MonitorCreated, MonitorGroupUpdated, MonitorIdArg, MonitorStateResult, MonitorUpdateResult,
    MonitorsCreated, PostIncidentUpdateArgs, PostMaintenanceUpdateArgs, PublishIncidentArgs,
    SetMonitorStateArgs, StatusPageWritten, UpdateComponentArgs, UpdateMaintenanceArgs,
    UpdateMonitorArgs, UpdateMonitorGroupArgs, UpdateStatusPageArgs,
};

use super::McpServer;
use super::args::requested_fields;

#[tool_router(router = write_router, vis = "pub(super)")]
impl McpServer {
    #[tool(
        description = "Run a check on a monitor immediately and record the result. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. A down result may fire the org's normal alerts. Heartbeat monitors cannot be probed (they wait for your systems to ping them). Not read-only.",
        title = "Run check now",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn run_check_now(
        &self,
        Parameters(args): Parameters<MonitorIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<CheckRunResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id });
        let result = self.run_check_now_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "run_check_now", args_json, result)
            .await
    }

    #[tool(
        description = "Pause a monitor (stop its checks until resumed). For planned work, create_maintenance holds paging instead while the checks keep running. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only; idempotent.",
        title = "Pause monitor",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    async fn pause_monitor(
        &self,
        Parameters(args): Parameters<MonitorIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MonitorStateResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id });
        let result = self.set_enabled_inner(&ctx, &auth, &args, false).await;
        self.finish(pool, &auth, "pause_monitor", args_json, result)
            .await
    }

    #[tool(
        description = "Set the state of a manual monitor: up, degraded or down. A manual monitor has no probe; its state is whatever an operator last set, for a service only people can judge, such as a SIP trunk, a carrier link or a partner's back office. Down or degraded opens an incident within about 30 seconds, which pages the monitor's channels unless a maintenance window holds it, and shows on its status pages as a major outage or degraded performance; up closes the incident. A paused monitor, or one the plan no longer covers, keeps the state and acts on it once it runs again. The note becomes the incident's cause, so make it a reason a responder can act on. Refused for any other kind of monitor. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only; idempotent.",
        title = "Set manual monitor state",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    async fn set_monitor_state(
        &self,
        Parameters(args): Parameters<SetMonitorStateArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<ManualStateSet>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id, "state": args.state, "note": args.note });
        let result = self.set_manual_state_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "set_monitor_state", args_json, result)
            .await
    }

    /// Create a monitor. The check runs once first and its result is shown in
    /// the confirmation, so a misconfigured check is visible before it exists.
    #[tool(
        description = "Create a monitor for an http, tcp, ping, dns, tls_cert, domain_expiry, heartbeat or manual check. A manual monitor has nothing to probe; set its state afterwards with set_monitor_state. The check is run once before anything is saved and the result is shown to the user along with every setting it would apply; where the client can show a prompt, nothing is created unless they approve; otherwise the monitor is created on the token's scope and the trial result comes back with it. Bind it to alerts as you create it: pass channel_ids from list_notification_channels (this needs the channels:read scope), and if the org has no channel yet, say so rather than leaving a monitor that pages nobody. Leave regions unset unless the user named where they want the check to run from — omitted, it probes from the operator's default set, which is already the intended coverage; naming more regions than the plan allows is refused outright. Request headers and a request body can be set, but a credential must be referenced rather than pasted: write `Bearer {{ my_key }}` and call list_variables for the keys this org has. A URL carrying a username or password is refused, and browser flows cannot be created here — add those in the app. Not read-only.",
        title = "Create monitor",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn create_monitor(
        &self,
        Parameters(args): Parameters<CreateMonitorArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MonitorCreated>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let result = self.create_monitor_inner(&ctx, &auth, &args).await;
        let args_json = match &result {
            Ok(Json(created)) => json!({
                "id": created.id,
                "name": created.name,
                "address": created.address,
                "interval_secs": created.interval_secs,
                // A caller's choice now, and this row is its only record.
                "regions": created.regions,
                // Who this pages is the part an incident review asks about.
                "alerts": created.alerts,
            }),
            Err(_) => json!({ "name": args.name, "regions": args.regions }),
        };
        self.finish(pool, &auth, "create_monitor", args_json, result)
            .await
    }

    /// Retune an existing monitor's alerting and cadence. Read it first with
    /// `get_monitor`: tags and channel bindings are replaced whole, not merged.
    #[tool(
        description = "Change how loudly a monitor is watched: check interval, alert confirmations, recovery notices, reminder interval, tags, group, the multi-region detection quorum, and which notification channels it alerts (channel_ids replaces the whole set, and needs the channels:read scope). It cannot change what the check watches — name, address, assertions, expected status, headers, body, probe regions and owner are refused. A monitor managed by Terraform is refused outright. Shows the old and new value of every field before it runs, where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Retune monitor",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    async fn update_monitor(
        &self,
        Parameters(args): Parameters<UpdateMonitorArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MonitorUpdateResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let result = self.update_monitor_inner(&ctx, &auth, &args).await;
        // This path leaves `write_source` alone, so the audit row is the only
        // record of what an MCP client changed.
        let args_json = match &result {
            Ok(Json(applied)) => json!({ "id": args.id, "changes": applied.changes }),
            Err(_) => json!({ "id": args.id, "requested": requested_fields(&args) }),
        };
        self.finish(pool, &auth, "update_monitor", args_json, result)
            .await
    }

    #[tool(
        description = "Change a monitor group: its name, whether it alerts as one (a member's failure opens one group incident that pages the group's channels, and the members' own stay quiet), which notification channels the group incident alerts (channel_ids replaces the whole set, and needs the channels:read scope), the reminder interval, whether another member going down sends a message, when the group is down (down_rule count with down_count members failing, or all of them), and whether its channels get a notice when a member fails below that (below_rule_notice). Turning alert as one on or off changes only failures that start afterwards. A change of the rule applies at once: a rule the members failing now already meet opens the group incident and alerts, and one they no longer meet closes it with a recovery. A group managed by Terraform is refused outright. Shows the old and new value of every field before it runs, where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Change monitor group",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    async fn update_monitor_group(
        &self,
        Parameters(args): Parameters<UpdateMonitorGroupArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MonitorGroupUpdated>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let result = self.update_monitor_group_inner(&ctx, &auth, &args).await;
        let args_json = match &result {
            Ok(Json(applied)) => json!({ "id": args.id, "changes": applied.changes }),
            Err(_) => json!({ "id": args.id }),
        };
        self.finish(pool, &auth, "update_monitor_group", args_json, result)
            .await
    }

    #[tool(
        description = "Resume a paused monitor (restart its checks). Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only; idempotent.",
        title = "Resume monitor",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn resume_monitor(
        &self,
        Parameters(args): Parameters<MonitorIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MonitorStateResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id });
        let result = self.set_enabled_inner(&ctx, &auth, &args, true).await;
        self.finish(pool, &auth, "resume_monitor", args_json, result)
            .await
    }

    #[tool(
        description = "Acknowledge an incident: take ownership and halt escalation. Internal/operational only — does NOT post anything to the public status page. Use post_incident_update for customer-facing updates. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Acknowledge incident",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn acknowledge_incident(
        &self,
        Parameters(args): Parameters<IncidentActionArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<IncidentActionResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id });
        let result = self.acknowledge_incident_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "acknowledge_incident", args_json, result)
            .await
    }

    #[tool(
        description = "Resolve an incident (mark the operational state resolved). Internal only — does not post to the public status page. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Resolve incident",
        // Closing a live incident ends the escalation that would page someone.
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true)
    )]
    async fn resolve_incident(
        &self,
        Parameters(args): Parameters<IncidentActionArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<IncidentActionResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id });
        let result = self.resolve_incident_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "resolve_incident", args_json, result)
            .await
    }

    #[tool(
        description = "Post a public, customer-facing update to an incident's status-page timeline (phase + message). This is what your subscribers and status-page visitors see. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Post incident update",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn post_incident_update(
        &self,
        Parameters(args): Parameters<PostIncidentUpdateArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<IncidentUpdatePosted>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id, "phase": args.phase });
        let result = self.post_incident_update_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "post_incident_update", args_json, result)
            .await
    }

    #[tool(
        description = "Publish an incident so it appears on every status page carrying the affected monitor, optionally seeding the public title and description. An incident with no monitor needs `status_page_ids` naming the pages to show it on; the list replaces its pages, so start from `get_incident`'s `status_page_ids`. Status-page subscribers may be notified. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only; idempotent.",
        title = "Publish incident",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn publish_incident(
        &self,
        Parameters(args): Parameters<PublishIncidentArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<IncidentVisibilityResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id });
        let result = self.publish_incident_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "publish_incident", args_json, result)
            .await
    }

    #[tool(
        description = "Hide a published incident from the public status pages again. Its operator timeline is untouched. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only; idempotent.",
        title = "Unpublish incident",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    async fn unpublish_incident(
        &self,
        Parameters(args): Parameters<IncidentIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<IncidentVisibilityResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id });
        let result = self.unpublish_incident_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "unpublish_incident", args_json, result)
            .await
    }

    #[tool(
        description = "Create several monitors at once, with one confirmation covering the batch where the client can show a prompt. Every check is run once first and all the results are shown together, so a misconfigured endpoint is visible before anything is saved. An item that fails validation or its trial run is reported in the results and the rest are still created. Prefer this over repeated create_monitor calls whenever the user names more than one thing to watch: it costs them one prompt instead of many. Same per-monitor fields and same limits as create_monitor. Not read-only.",
        title = "Create monitors",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn create_monitors(
        &self,
        Parameters(args): Parameters<CreateMonitorsArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MonitorsCreated>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let result = self.create_monitors_inner(&ctx, &auth, &args).await;
        // Target creation writes no org_audit_log row, so this is the only
        // record of what a batch brought into existence.
        let args_json = match &result {
            Ok(Json(batch)) => json!({
                "requested": args.monitors.len(),
                "created": batch.created,
                "monitors": batch.results,
            }),
            Err(_) => json!({ "requested": args.monitors.len() }),
        };
        self.finish(pool, &auth, "create_monitors", args_json, result)
            .await
    }

    #[tool(
        description = "Create a status page. It is created unpublished unless you pass enabled, so its components can be curated before anyone can read it. The slug is the page's public address: it is first-come across the platform and moving it later breaks every existing link, so confirm it with the user rather than inventing one. Pass access with protected true to make it private: only the listed domains and addresses can open it, after signing in with a code sent to their email (Team plan). Add monitors to it with add_status_page_components. Not read-only.",
        title = "Create status page",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn create_status_page(
        &self,
        Parameters(args): Parameters<CreateStatusPageArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<StatusPageWritten>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "slug": args.slug, "name": args.name });
        let result = self.create_status_page_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "create_status_page", args_json, result)
            .await
    }

    #[tool(
        description = "Rename a status page, move it to a new slug, publish and unpublish it, change who may open it, or set the IANA time zone of its subscriber emails. An omitted field is left alone. Changing the slug moves the public URL and breaks existing links. access replaces the page's access settings and list whole: protected true makes it private to the listed domains and addresses (Team plan), and removes subscribers the list does not cover; protected false makes it public again and keeps the list. Not read-only; idempotent.",
        title = "Update status page",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    async fn update_status_page(
        &self,
        Parameters(args): Parameters<UpdateStatusPageArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<StatusPageWritten>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "slug": args.slug });
        let result = self.update_status_page_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "update_status_page", args_json, result)
            .await
    }

    #[tool(
        description = "Add monitors to a status page as public components, in one confirmation where the client can show a prompt. Give each a public_name the page's readers will understand, since the monitor's own name is operator-facing, and a public_group to file related components together. Monitors already on the page are reported as such rather than duplicated. detail_link_enabled publishes a per-monitor detail view that shows the monitor's real name and address, not public_name. groups adds monitor groups as live sections: a heading with the group's state by its own rule, every member as its own row, and members that join or leave the group joining or leaving the page; members past the plan's public component limit stay off. member_display collapsed shows a group as one card a reader can open, and hidden as the card alone, with the members never named on the page. Not read-only.",
        title = "Add status page components",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn add_status_page_components(
        &self,
        Parameters(args): Parameters<AddComponentsArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<ComponentsAdded>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "slug": args.slug, "count": args.components.len() });
        let result = self
            .add_status_page_components_inner(&ctx, &auth, &args)
            .await;
        self.finish(pool, &auth, "add_status_page_components", args_json, result)
            .await
    }

    #[tool(
        description = "Change how one monitor is presented on a status page: its public name, description, group or position; or, with section_id, a group section's heading or how it shows its members (member_display: shown, collapsed or hidden). An omitted field is left alone. A section member's heading is its section's, so its public_group does nothing. Not read-only; idempotent.",
        title = "Update status page component",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn update_status_page_component(
        &self,
        Parameters(args): Parameters<UpdateComponentArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<ComponentUpdated>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({
            "slug": args.slug,
            "monitor_id": args.monitor_id,
            "section_id": args.section_id,
        });
        let result = self
            .update_status_page_component_inner(&ctx, &auth, &args)
            .await;
        self.finish(
            pool,
            &auth,
            "update_status_page_component",
            args_json,
            result,
        )
        .await
    }

    #[tool(
        description = "Schedule a maintenance window for planned work on some monitors. While it runs they show as under maintenance on every published status page that carries them, and unless suppress_alerts is false nobody is paged for them: checks keep running and incidents still open, so the history stays honest, and an incident still open when the window ends pages then. Prefer this over pause_monitor for planned work. Subscribers of those status pages are notified when it is scheduled and again when it ends. Times are RFC 3339; the end must be in the future and at most 30 days after the start. Shows the window, its monitors, whether paging is held and where it is announced, where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Schedule maintenance",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn create_maintenance(
        &self,
        Parameters(args): Parameters<CreateMaintenanceArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MaintenanceWindowView>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let result = self.create_maintenance_inner(&ctx, &auth, &args).await;
        // Title and description are public copy, which the audit never records.
        let args_json = match &result {
            Ok(Json(window)) => json!({
                "id": window.id,
                "starts_at": window.starts_at,
                "ends_at": window.ends_at,
                "monitor_ids": window.monitors.iter().map(|m| &m.id).collect::<Vec<_>>(),
                "suppress_alerts": window.suppress_alerts,
            }),
            Err(_) => json!({
                "starts_at": args.starts_at,
                "ends_at": args.ends_at,
                "monitors": args.monitor_ids.len(),
            }),
        };
        self.finish(pool, &auth, "create_maintenance", args_json, result)
            .await
    }

    #[tool(
        description = "Edit an upcoming or running maintenance window: its title, description, start, end, the monitors it covers (monitor_ids replaces the whole set) or whether it holds their paging. end_now ends a running window at once and keeps it as completed work. A completed or cancelled window is history and is refused. Shows the old and new value of every field before it runs, where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Edit maintenance",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    async fn update_maintenance(
        &self,
        Parameters(args): Parameters<UpdateMaintenanceArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MaintenanceUpdateResult>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let result = self.update_maintenance_inner(&ctx, &auth, &args).await;
        let args_json = match &result {
            Ok(Json(applied)) => json!({
                "id": args.id,
                "changed": applied.changes.iter().map(|c| &c.field).collect::<Vec<_>>(),
            }),
            Err(_) => json!({ "id": args.id }),
        };
        self.finish(pool, &auth, "update_maintenance", args_json, result)
            .await
    }

    #[tool(
        description = "Cancel a maintenance window that has not ended. It leaves the status pages, stops holding paging, and stays listed under past as a record; subscribers already told about it are not sent a cancellation. To stop a running window early and keep it as completed work, use update_maintenance with end_now instead. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Cancel maintenance",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true
        )
    )]
    async fn cancel_maintenance(
        &self,
        Parameters(args): Parameters<MaintenanceIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MaintenanceWindowView>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id });
        let result = self.cancel_maintenance_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "cancel_maintenance", args_json, result)
            .await
    }

    #[tool(
        description = "Post an update to a maintenance window: say the work is running late, that it finished, or what changed. Works on an upcoming, running or completed window (a completed window is read-only otherwise, so this is how to add a closing note), not on a cancelled one. The update shows on the status pages that show the window and goes to their email and webhook subscribers; it cannot be edited or removed. Asks for confirmation where the client can show a prompt; otherwise runs on the token's scope. Not read-only.",
        title = "Post maintenance update",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn post_maintenance_update(
        &self,
        Parameters(args): Parameters<PostMaintenanceUpdateArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Json<MaintenanceWindowView>, McpToolError> {
        let auth = McpAuth::from_ctx(&ctx)?;
        let pool = self.require_pool()?;
        let args_json = json!({ "id": args.id, "length": args.message.chars().count() });
        let result = self.post_maintenance_update_inner(&ctx, &auth, &args).await;
        self.finish(pool, &auth, "post_maintenance_update", args_json, result)
            .await
    }
}
