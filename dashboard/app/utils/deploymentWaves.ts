import type { BadgeVariant } from "@teton/smith-ui";
import type { DeploymentDeviceState } from "../api-client.ts";

const STATE_BADGE: Record<
	DeploymentDeviceState,
	{ variant: BadgeVariant; label: string }
> = {
	updated: { variant: "green", label: "Updated" },
	updating: { variant: "blue", label: "Updating" },
	scheduled: { variant: "gray", label: "Scheduled" },
	offline: { variant: "yellow", label: "Offline" },
	superseded: { variant: "purple", label: "Superseded" },
	timed_out: { variant: "orange", label: "Timed out" },
};

/** Falls back to "Unknown" so a state added to the API later can't break the page. */
export const deviceStateBadge = (state: string | null | undefined) =>
	state && Object.hasOwn(STATE_BADGE, state)
		? STATE_BADGE[state as DeploymentDeviceState]
		: { variant: "gray" as const, label: "Unknown" };
