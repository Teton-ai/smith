import assert from "node:assert/strict";
import test from "node:test";
import { deviceStateBadge } from "../app/utils/deploymentWaves.ts";

test("known state", () => {
	assert.deepEqual(deviceStateBadge("updated"), {
		variant: "green",
		label: "Updated",
	});
});

for (const state of [undefined, null, "", "rebooting", "constructor"]) {
	test(`missing or unknown state ${JSON.stringify(state)}`, () => {
		assert.deepEqual(deviceStateBadge(state), {
			variant: "gray",
			label: "Unknown",
		});
	});
}
