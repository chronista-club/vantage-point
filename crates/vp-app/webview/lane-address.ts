/** lead lane の予約名（識別子）。Rust `vp_paths::ROOT_LANE_NAME` と同値。表示名 [`LEAD_DISPLAY_NAME`] とは別物。 */
export const LEAD_LANE_NAME = "lead";

export const LEAD_DISPLAY_NAME = "lead";

/** 旧世代の予約名。address / env / 永続 state に残るので受理する。 */
const LEGACY_LEAD_NAMES = ["conductor", "root", "main"];

export function isLeadLaneName(name: string): boolean {
	return name === LEAD_LANE_NAME || LEGACY_LEAD_NAMES.includes(name);
}

export function repoOfAddress(address: string): string {
	return address.split("/")[0] ?? "";
}

/** address の lane 名。分節を探さず「最後の分節」を取る — 中間の分節の世代違いに依らず同じ答えになる。 */
export function laneNameOfAddress(address: string): string {
	const parts = address.split("/");
	return parts.length >= 2 ? (parts.pop() ?? "") : "";
}

export function isLeadAddress(address: string): boolean {
	return isLeadLaneName(laneNameOfAddress(address));
}

export function subNameOfAddress(address: string): string | null {
	if (isLeadAddress(address)) return null;
	const name = laneNameOfAddress(address);
	return name === "" ? null : name;
}
