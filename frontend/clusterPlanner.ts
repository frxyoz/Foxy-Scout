import { invoke } from "@tauri-apps/api/core";
import type { PlanInput, Solution } from "./planner";

export type ClusterSummary = {
  job_id: string;
  status: string;
  best: Solution | null;
  nodes: number;
  pruned: number;
  queued: number;
  leased: number;
  done: number;
  upper_bound: number | null;
};

export type ClusterHistory = {
  id: string;
  revision: string;
  rule: string;
  roles: string[];
  currency: string;
  usdPerUnitMicros: number;
};

const PREFIX = "foxy-cluster-planner-v1:";
const VALID_ID = /^planner-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

export function readClusterHistory(career: string, storage: Pick<Storage, "getItem"> = localStorage): ClusterHistory[] {
  if (!career) return [];
  try {
    const value: unknown = JSON.parse(storage.getItem(PREFIX + career) || "[]");
    if (!Array.isArray(value)) return [];
    return value.filter((item): item is ClusterHistory =>
      !!item && VALID_ID.test(item.id) && typeof item.revision === "string" &&
      typeof item.rule === "string" && Array.isArray(item.roles) &&
      item.roles.every((role: unknown) => typeof role === "string") &&
      typeof item.currency === "string" && Number.isSafeInteger(item.usdPerUnitMicros) && item.usdPerUnitMicros > 0,
    ).slice(-20);
  } catch { return []; }
}

export function saveClusterHistory(career: string, history: ClusterHistory[], storage: Pick<Storage, "setItem"> = localStorage): void {
  if (!career) return;
  try { storage.setItem(PREFIX + career, JSON.stringify(history.slice(-20))); } catch { /* Storage may be unavailable. */ }
}

export function clusterConfigured(): Promise<boolean> { return invoke<boolean>("cluster_configured"); }
export function clusterSubmit(input: PlanInput): Promise<ClusterSummary> { return invoke<ClusterSummary>("cluster_submit", { input }); }
export function clusterStatus(id: string): Promise<ClusterSummary> { return invoke<ClusterSummary>("cluster_status", { id }); }
export function clusterCancel(id: string): Promise<void> { return invoke<void>("cluster_cancel", { id }); }
