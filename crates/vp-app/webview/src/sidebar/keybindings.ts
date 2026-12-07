import { installDirectiveHandler } from "../shortcuts/chord";
import { actionByKey } from "./actions/registry";
import { selectLaneByNumber } from "./actions/handlers";
import {
	deleteHintLabel,
	deleteHintVisible,
	laneSelectHintLabel,
	laneSelectHintVisible,
} from "./directive-state";

export {
	deleteHintLabel,
	deleteHintVisible,
	laneSelectHintLabel,
	laneSelectHintVisible,
};

export function dispatchDirective(key: string): void {
	const action = actionByKey(key);
	if (action) {
		action.run();
	} else {
		console.debug("[directive] 未登録:", key);
	}
}

export function installSidebarKeybindings(): void {
	installDirectiveHandler({
		exec: dispatchDirective,
		selectLane: selectLaneByNumber,
	});
}
