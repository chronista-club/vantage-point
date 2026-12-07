import type { BundledFieldSpec } from "./editor/field-spec";

export const EDGE_ANCHORS = ["top", "center", "bottom"] as const;
export type EdgeAnchor = (typeof EDGE_ANCHORS)[number];

export interface EdgeResidentDef {
	readonly id: string;
	readonly anchor: EdgeAnchor;
	readonly order: number;
	readonly hostId: string;
	readonly relocateToRightSidebar: boolean;
	readonly content: "solid" | "static";
	readonly fields?: readonly BundledFieldSpec[];
}

export const EDGE_RESIDENT_REGISTRY = [
	{
		id: "new",
		anchor: "top",
		order: 0,
		hostId: "edge-rail-new-host",
		relocateToRightSidebar: true,
		content: "solid",
	},
	{
		id: "stowed",
		anchor: "center",
		order: 0,
		hostId: "edge-rail-stow-host",
		relocateToRightSidebar: true,
		content: "solid",
	},
	{
		id: "board",
		anchor: "bottom",
		order: 0,
		hostId: "board-handle",
		relocateToRightSidebar: true,
		content: "static",
	},
	{
		id: "prs",
		anchor: "bottom",
		order: 1,
		hostId: "rail-pr-host",
		relocateToRightSidebar: false,
		content: "solid",
	},
] as const satisfies readonly EdgeResidentDef[];

export type EdgeResident = (typeof EDGE_RESIDENT_REGISTRY)[number];
export type EdgeResidentId = EdgeResident["id"];
export type SolidEdgeResidentId = Extract<EdgeResident, { content: "solid" }>["id"];

const anchorRank = (a: EdgeAnchor): number => EDGE_ANCHORS.indexOf(a);

export function edgeResidentsInRailOrder<D extends EdgeResidentDef>(registry: readonly D[]): D[] {
	return [...registry].sort((a, b) => anchorRank(a.anchor) - anchorRank(b.anchor) || a.order - b.order);
}

export function edgeResidentsAt<D extends EdgeResidentDef>(registry: readonly D[], anchor: EdgeAnchor): D[] {
	return edgeResidentsInRailOrder(registry).filter((r) => r.anchor === anchor);
}

export function relocatedResidentHostIds(registry: readonly EdgeResidentDef[]): string[] {
	return edgeResidentsInRailOrder(registry)
		.filter((r) => r.relocateToRightSidebar)
		.map((r) => r.hostId);
}
