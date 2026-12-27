/** 管理 API 的工具目录；此契约独立于 Agent 线协议。 */
export interface Platform {
  os: string;
  arch: string;
  os_versions?: string;
  status?: string;
  min_windows_build?: number;
  max_windows_build?: number;
}
export interface PlatformTest {
  os: string;
  arch: string;
  environment: string;
  desktop: boolean;
  status: string;
  result: string;
  tested_at: string;
}
export interface ToolPackage {
  tool: {
    id: string;
    version: string;
    platforms: Platform[];
    requires_desktop?: boolean;
    package: { size: number; sha256: string; url: string };
    startup: {
      interface: string;
      executable: string;
      args: string[];
      browser_adapter?: string;
      browser_executable?: string;
    };
    [key: string]: unknown;
  };
  source: { kind: string };
  file_verified: boolean;
  tests: PlatformTest[];
}
export interface ToolVersion {
  version: string;
  packages: ToolPackage[];
}
export interface ManagedTool {
  id: string;
  name: string;
  purpose: string;
  instructions: string;
  examples: string[];
  dependencies: string[];
  enabled: boolean;
  versions: ToolVersion[];
}
export type SyncStatus =
  | "synced"
  | "pending"
  | "update_pending"
  | "apply_failed"
  | "offline"
  | "upgrade_required";
export interface SyncNode {
  agent_instance_id: string;
  hostname: string;
  supported: boolean;
  online: boolean;
  applied_revision: number | null;
  synced: boolean;
  sync_status: SyncStatus;
}
export interface Catalog {
  revision: number;
  enabled: boolean;
  guide_markdown?: string;
  tools: ManagedTool[];
  nodes: SyncNode[];
  audit?: {
    created_at: string;
    actor: string;
    action: string;
    result: string;
    revision: number;
  }[];
}
export interface ToolStatsSummary {
  days: number;
  total_invocations: number;
  executed_count: number;
  success_count: number;
  failed_count: number;
  rejected_count: number;
  success_rate: number | null;
  avg_duration_ms: number;
  open_feedback_count: number;
}
export interface ToolStatsBucket {
  tool_id: string;
  version: string;
  start_count: number;
  call_count: number;
  validate_count: number;
  success_count: number;
  failed_count: number;
  rejected_count: number;
  success_rate: number | null;
  avg_duration_ms: number;
  open_feedback_count: number;
  last_used_at: string;
}
export interface ErrorCodeCount {
  error_code: string;
  outcome: string;
  count: number;
}
export interface PlatformFailureCount {
  os_family: string;
  arch: string;
  windows_build: number | null;
  executed_count: number;
  failed_count: number;
}
export interface RecentFailureEntry {
  id: number;
  occurred_at: string;
  tool_id: string;
  version: string;
  tool_name: string;
  op_kind: string;
  outcome: string;
  error_code: string;
  error_summary: string;
  duration_ms: number;
  os_family: string;
  arch: string;
  windows_build: number | null;
}
export interface ToolTelemetryOverview {
  summary: ToolStatsSummary;
  by_tool: ToolStatsBucket[];
  error_distribution: ErrorCodeCount[];
  platform_failures: PlatformFailureCount[];
  recent_failures: RecentFailureEntry[];
}
export interface ToolFeedbackEntry {
  id: number;
  created_at: string;
  tool_id: string;
  version: string;
  tool_name: string;
  problem_type: string;
  summary: string;
  sanitized_error: string;
  suggested_fix: string;
  os_family: string;
  arch: string;
  windows_build: number | null;
  reporter_tag: string;
  status: "open" | "resolved" | "ignored" | string;
}
export interface ToolFeedbackPage {
  total: number;
  open_count: number;
  items: ToolFeedbackEntry[];
}
