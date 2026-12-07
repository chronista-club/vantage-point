import type { DirectiveSemantic } from "../../shortcuts/chord-table";

export interface Action {
	id: string;
	key?: string;
	title: string;
	description: string;
	semantic: DirectiveSemantic;
	run(): void;
}
