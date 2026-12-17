"use client";

import { useQueryClient } from "@tanstack/react-query";
import { Button, DropdownMenu, LabelChip } from "@teton/smith-ui";
import { isAxiosError } from "axios";
import {
	BarChart3,
	Check,
	Clock,
	Copy,
	Cpu,
	ExternalLink,
	GitBranch,
	LoaderCircle,
	Pin,
	PinOff,
	Power,
	ScrollText,
	ShieldOff,
	Tag,
	Tags,
	Terminal,
} from "lucide-react";
import { useRef, useState } from "react";
import { Link, useNavigate } from "react-router";
import {
	BULK_COMMAND_OPTIONS,
	buildCommand,
	CommandFields,
	commandIsValid,
	getCommandErrorMessage,
	useCommandForm,
} from "@/app/(private)/commands/shared";
import {
	type CommandRecipe,
	type Device,
	getGetDashboardQueryKey,
	getGetDeviceInfoQueryKey,
	getGetDevicesInfiniteQueryKey,
	getGetDevicesQueryKey,
	useGetRecipes,
	useIssueCommandsToDevices,
	useRevokeDevice,
	useTriggerRecipe,
	useUpdateDevicesFollowLatest,
} from "@/app/api-client";
import { DevicePinBadge } from "@/app/components/DevicePinBadge";
import { Modal } from "@/app/components/modal";
import { useConfig } from "@/app/hooks/config";
import { architectureIcon } from "@/app/utils/release";

const Tooltip = ({
	children,
	content,
}: {
	children: React.ReactNode;
	content: string;
}) => {
	const [isVisible, setIsVisible] = useState(false);
	const [position, setPosition] = useState<"top" | "right" | "left">("top");
	const containerRef = useRef<HTMLDivElement>(null);

	const handleMouseEnter = () => {
		setIsVisible(true);
		if (containerRef.current) {
			const rect = containerRef.current.getBoundingClientRect();
			const viewportWidth = window.innerWidth;

			// Estimate tooltip width (adjust based on content length)
			const estimatedTooltipWidth = content.length * 8 + 32; // rough estimate

			// If tooltip would be cut off on the right side, position it to the left
			if (rect.right + estimatedTooltipWidth > viewportWidth - 20) {
				// 20px buffer
				setPosition("left");
			} else if (rect.left < 150) {
				setPosition("right");
			} else {
				setPosition("top");
			}
		}
	};

	return (
		<div
			ref={containerRef}
			className="relative inline-block"
			onMouseEnter={handleMouseEnter}
			onMouseLeave={() => setIsVisible(false)}
		>
			{children}
			{isVisible &&
				(position === "top" ? (
					<div className="absolute bottom-full left-1/2 transform -translate-x-1/2 mb-2 px-2 py-1 text-xs text-white bg-gray-800 rounded shadow-lg whitespace-nowrap z-50 pointer-events-none">
						{content}
						<div className="absolute top-full left-1/2 transform -translate-x-1/2 w-0 h-0 border-l-4 border-r-4 border-t-4 border-l-transparent border-r-transparent border-t-gray-800"></div>
					</div>
				) : position === "right" ? (
					<div className="absolute left-full top-1/2 transform -translate-y-1/2 ml-2 px-2 py-1 text-xs text-white bg-gray-800 rounded shadow-lg whitespace-nowrap z-50 pointer-events-none">
						{content}
						<div className="absolute right-full top-1/2 transform -translate-y-1/2 w-0 h-0 border-t-4 border-b-4 border-r-4 border-t-transparent border-b-transparent border-r-gray-800"></div>
					</div>
				) : (
					<div className="absolute right-full top-1/2 transform -translate-y-1/2 mr-2 px-2 py-1 text-xs text-white bg-gray-800 rounded shadow-lg whitespace-nowrap z-50 pointer-events-none">
						{content}
						<div className="absolute left-full top-1/2 transform -translate-y-1/2 w-0 h-0 border-t-4 border-b-4 border-l-4 border-t-transparent border-b-transparent border-l-gray-800"></div>
					</div>
				))}
		</div>
	);
};

/** Keeps the header a single line for typical fleets; the rest sit behind a
 *  "+N" tooltip and the full set stays on the System tab. */
const VISIBLE_LABELS = 3;

/** A device still off its target release after this long has stopped updating
 *  and started failing. */
const UPDATING_GRACE_MINUTES = 30;

/**
 * Where a device stands against its target release: `scheduled` while a
 * staggered rollout hasn't reached its bucket yet, `updating` while the
 * upgrade is plausibly in flight, `outdated` once it has clearly failed, and
 * `null` when the device is already on target.
 *
 * Lives here with the grace period rather than in the Overview, which is its
 * only caller.
 */
export const getDeviceUpdateStatus = (
	device: Device | undefined,
):
	| { status: "scheduled"; eligibleAt: Date }
	| { status: "updating" | "outdated"; duration: string }
	| null => {
	const pending =
		device?.release_id &&
		device.target_release_id &&
		device.release_id !== device.target_release_id;
	if (!pending) return null;

	if (device.target_release_eligible_at) {
		const eligibleAt = new Date(device.target_release_eligible_at);
		if (eligibleAt.getTime() > Date.now())
			return { status: "scheduled", eligibleAt };
	}

	// The grace runs from when the device was allowed to move, not from when a
	// staggered rollout wrote its target.
	const since =
		device.target_release_eligible_at ?? device.target_release_id_set_at;
	if (!since) return { status: "outdated", duration: "" }; // No timestamp = legacy

	const setAt = new Date(since);
	const now = new Date();
	const diffMinutes = Math.floor(
		(now.getTime() - setAt.getTime()) / (1000 * 60),
	);
	const diffHours = Math.floor(diffMinutes / 60);
	const diffDays = Math.floor(diffHours / 24);

	let duration: string;
	if (diffDays > 0) {
		duration = `${diffDays}d`;
	} else if (diffHours > 0) {
		duration = `${diffHours}h`;
	} else {
		duration = `${diffMinutes}m`;
	}

	return {
		status: diffMinutes < UPDATING_GRACE_MINUTES ? "updating" : "outdated",
		duration,
	};
};

interface DeviceHeaderProps {
	device: Device;
	serial: string;
}

const DeviceHeader: React.FC<DeviceHeaderProps> = ({ device, serial }) => {
	const queryClient = useQueryClient();
	const [pinError, setPinError] = useState<string | null>(null);
	const {
		mutate: updateFollowLatest,
		isPending: isUpdatingPin,
		variables: pinVariables,
	} = useUpdateDevicesFollowLatest({
		mutation: {
			onSuccess: async (receipt) => {
				if (receipt.devices_updated !== 1) {
					setPinError("Device was not updated. Refresh and try again.");
				}
				await Promise.all([
					queryClient
						.invalidateQueries(
							{
								queryKey: getGetDeviceInfoQueryKey(serial),
							},
							{ throwOnError: true },
						)
						.catch(() => {
							if (receipt.devices_updated === 1) {
								setPinError(
									"Pin setting saved, but device details could not be refreshed. Refresh the page to see the current state.",
								);
							}
						}),
					queryClient.invalidateQueries({
						queryKey: getGetDevicesQueryKey(),
					}),
					queryClient.invalidateQueries({
						queryKey: getGetDevicesInfiniteQueryKey(),
					}),
					queryClient.invalidateQueries({
						queryKey: getGetDashboardQueryKey(),
					}),
				]);
			},
			onError: (error) => {
				setPinError(
					isAxiosError(error) && error.response?.status === 403
						? "You do not have permission to change device pins."
						: "Could not change device pin. Please try again.",
				);
			},
		},
	});
	const pinProgressLabel = pinVariables?.data.follow_latest
		? "Unpinning…"
		: "Pinning…";
	const handleTogglePin = () => {
		if (isUpdatingPin) return;
		setPinError(null);
		updateFollowLatest({
			data: { devices: [device.id], follow_latest: !device.follow_latest },
		});
	};
	const [sshCopied, setSshCopied] = useState(false);
	const [showRunModal, setShowRunModal] = useState(false);
	const [showRebootModal, setShowRebootModal] = useState(false);
	const [showRevokeModal, setShowRevokeModal] = useState(false);
	const [revokeError, setRevokeError] = useState<string | null>(null);
	const [showRecipeModal, setShowRecipeModal] = useState(false);
	const [selectedRecipeId, setSelectedRecipeId] = useState<number | null>(null);
	const [recipeTriggered, setRecipeTriggered] = useState(false);
	const [recipeError, setRecipeError] = useState<string | null>(null);
	const {
		command: runCommandState,
		setCommand: setRunCommandState,
		error: runCommandError,
		setError: setRunCommandError,
		reset: resetRunCommand,
	} = useCommandForm("Ping");
	const { config } = useConfig();
	const navigate = useNavigate();

	const { data: recipesData, isLoading: isLoadingRecipes } = useGetRecipes();
	const recipes: CommandRecipe[] = Array.isArray(recipesData)
		? (recipesData as CommandRecipe[])
		: [];

	const { mutate: triggerRecipe, isPending: isTriggeringRecipe } =
		useTriggerRecipe();

	const closeRecipeModal = () => {
		if (isTriggeringRecipe) return;
		setShowRecipeModal(false);
		setSelectedRecipeId(null);
		setRecipeTriggered(false);
		setRecipeError(null);
	};

	const handleTriggerRecipe = () => {
		if (selectedRecipeId == null || !device?.id) return;
		// The API loads the recipe's commands server-side and gates on
		// `recipes:trigger`, so we only send the recipe id and target device.
		setRecipeError(null);
		triggerRecipe(
			{ recipeId: selectedRecipeId, data: { devices: [device.id] } },
			{
				onSuccess: () => {
					setRecipeError(null);
					setRecipeTriggered(true);
				},
				onError: () =>
					setRecipeError("Failed to trigger recipe. Please try again."),
			},
		);
	};

	// The variant actually dispatched, captured at submit time: `onError` fires
	// after the form may have been edited (or reset by closing the modal), so
	// reading `runCommandState.variant` there could name the wrong command.
	const submittedVariantRef = useRef(runCommandState.variant);

	const { mutate: issueCommands, isPending: isIssuingCommands } =
		useIssueCommandsToDevices({
			mutation: {
				onSuccess: (receipt) => {
					setShowRunModal(false);
					resetRunCommand();
					const commandId = receipt.commands.find(
						(command) => command.device === device.id,
					)?.cmd_id;
					navigate(
						`/devices/${serial}/commands${commandId != null ? `?id=${commandId}` : ""}`,
					);
				},
				onError: (error) => {
					console.error("Failed to issue command:", error);
					setRunCommandError(
						getCommandErrorMessage(error, submittedVariantRef.current),
					);
				},
			},
		});

	const { mutate: issueReboot, isPending: isRebooting } =
		useIssueCommandsToDevices({
			mutation: {
				onSuccess: () => {
					setShowRebootModal(false);
				},
				onError: (error) => {
					console.error("Failed to reboot device:", error);
				},
			},
		});

	const { mutate: revokeDevice, isPending: isRevoking } = useRevokeDevice({
		mutation: {
			onSuccess: () => {
				setShowRevokeModal(false);
				queryClient.invalidateQueries({
					queryKey: getGetDeviceInfoQueryKey(serial),
				});
			},
			onError: () =>
				setRevokeError("Failed to revoke device. Please try again."),
		},
	});

	const closeRevokeModal = () => {
		if (isRevoking) return;
		setShowRevokeModal(false);
		setRevokeError(null);
	};

	const handleRunCommand = () => {
		if (!commandIsValid(runCommandState) || !device?.id || isIssuingCommands)
			return;
		setRunCommandError(null);
		submittedVariantRef.current = runCommandState.variant;
		issueCommands({
			data: {
				devices: [device.id],
				commands: [
					{
						id: -1,
						command: buildCommand(runCommandState),
						continue_on_error: runCommandState.continue_on_error,
					},
				],
			},
		});
	};

	const handleReboot = () => {
		if (!device?.id) return;
		issueReboot({
			data: {
				devices: [device.id],
				commands: [
					{
						id: -1,
						command: "Restart",
						continue_on_error: false,
					},
				],
			},
		});
	};

	const getGrafanaUrl = () => {
		if (!config?.DEVICE_GRAFANA_URL) return null;
		return config.DEVICE_GRAFANA_URL.replace(
			"{serial_number}",
			device?.serial_number || serial,
		);
	};

	const handleSshTunnel = async () => {
		const command = `sm tunnel ${device?.serial_number || serial}`;
		try {
			await navigator.clipboard.writeText(command);
			setSshCopied(true);
			setTimeout(() => setSshCopied(false), 2000);
		} catch (err) {
			console.error("Failed to copy to clipboard:", err);
		}
	};
	if (!device) {
		return (
			<div className="bg-white rounded-lg border border-gray-200 p-4">
				<div className="flex items-center space-x-3">
					<div className="p-2.5 bg-gray-100 text-gray-600 rounded-lg">
						<Cpu className="w-7 h-7" />
					</div>
					<div className="flex-1">
						<div className="flex items-center space-x-3">
							<h1 className="text-xl font-bold text-gray-900">{serial}</h1>
						</div>
						<div className="flex items-center space-x-4 mt-1 text-sm text-gray-600">
							<span>Loading...</span>
						</div>
					</div>
				</div>
			</div>
		);
	}

	const formatTimeAgo = (date: string) => {
		const now = new Date();
		const past = new Date(date);
		const diff = now.getTime() - past.getTime();
		const minutes = Math.floor(diff / 60000);
		const hours = Math.floor(minutes / 60);
		const days = Math.floor(hours / 24);

		if (days > 0) return `${days}d ago`;
		if (hours > 0) return `${hours}h ago`;
		return `${minutes}m ago`;
	};

	const getDeviceStatus = () => {
		if (!device || !device.last_seen) return "offline";

		const lastSeen = new Date(device.last_seen);
		const now = new Date();
		const diffMinutes = (now.getTime() - lastSeen.getTime()) / (1000 * 60);

		return diffMinutes <= 3 ? "online" : "offline";
	};

	// Just reachability. Link type, quality and speeds live on the Network tab,
	// where they're readable rather than hidden in a header tooltip.
	const getStatusTooltip = () => {
		const lastSeenText = device?.last_seen
			? formatTimeAgo(device.last_seen)
			: "Never";
		return `${getDeviceStatus() === "online" ? "Online" : "Offline"}\nLast seen: ${lastSeenText}`;
	};

	const getDeviceName = () => device?.serial_number || serial;

	const status = getDeviceStatus();
	const update = getDeviceUpdateStatus(device);
	const labels = Object.entries(device.labels ?? {});
	const grafanaUrl = getGrafanaUrl();
	// The device runs its distribution's build, so that's what its hardware is.
	const architecture = device.release?.distribution_architecture;
	const DeviceIcon = architectureIcon(architecture);

	return (
		<div className="bg-white rounded-lg border border-gray-200 p-4">
			{/* actions stay on the right and only wrap below when the card is too
			    narrow, so the right-aligned menu always opens into the card */}
			<div className="flex flex-wrap items-center gap-3">
				<div className="flex flex-1 basis-64 items-center space-x-3 min-w-0">
					<Tooltip
						content={
							architecture ? architecture.toUpperCase() : "Unknown architecture"
						}
					>
						<div className="p-2.5 bg-gray-100 text-gray-600 rounded-lg flex-shrink-0 cursor-help">
							<DeviceIcon className="w-7 h-7" />
						</div>
					</Tooltip>
					<div className="flex-1 min-w-0">
						{/* No update chips here: a stalled update is the Overview's alert,
						    and an in-flight one isn't a problem worth a header badge. A
						    scheduled one only gets a plain line, so nobody mistakes the
						    wait for a stuck update. */}
						<div className="flex items-center gap-2 min-w-0">
							<Tooltip content={getStatusTooltip()}>
								<span
									className={`block w-2.5 h-2.5 flex-shrink-0 rounded-full cursor-help ${
										status === "online"
											? "bg-green-500 animate-pulse"
											: "bg-red-500"
									}`}
								/>
							</Tooltip>
							<h1 className="text-xl font-bold text-gray-900 leading-none truncate">
								{getDeviceName()}
							</h1>
						</div>
						<div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 text-sm text-gray-600">
							{device.release && (
								<div className="flex items-center space-x-2">
									<Link
										to={`/distributions/${device.release.distribution_id}`}
										className="flex items-center space-x-1 rounded hover:text-blue-600 hover:underline transition-colors"
									>
										<GitBranch className="w-4 h-4" />
										<span className="font-medium">
											{device.release.distribution_name}
										</span>
									</Link>
									<Link
										to={`/releases/${device.release.id}`}
										className="flex items-center space-x-1 rounded hover:text-blue-600 hover:underline transition-colors"
									>
										<Tag className="w-4 h-4" />
										<span>v{device.release.version}</span>
									</Link>
								</div>
							)}
							{isUpdatingPin ? (
								<output
									aria-live="polite"
									className="flex items-center gap-1 text-gray-500"
								>
									<LoaderCircle
										className="w-4 h-4 animate-spin motion-reduce:animate-none"
										aria-hidden="true"
									/>
									<span>{pinProgressLabel}</span>
								</output>
							) : (
								<DevicePinBadge device={device} plain />
							)}
							{update?.status === "scheduled" && (
								<Tooltip content="Waiting for its turn in a staggered rollout">
									<span className="flex items-center space-x-1 cursor-help">
										<Clock className="w-4 h-4" />
										<span>
											Scheduled, eligible at{" "}
											{update.eligibleAt.toLocaleTimeString([], {
												hour: "2-digit",
												minute: "2-digit",
											})}
										</span>
									</span>
								</Tooltip>
							)}
							{labels.length > 0 && (
								<div className="flex flex-wrap items-center gap-1.5">
									<Tags className="w-4 h-4 text-gray-400 flex-shrink-0" />
									{labels.slice(0, VISIBLE_LABELS).map(([key, value]) => (
										<LabelChip key={key} name={key} value={value} />
									))}
									{labels.length > VISIBLE_LABELS && (
										<Tooltip
											content={labels
												.slice(VISIBLE_LABELS)
												.map(([key, value]) => `${key}: ${value}`)
												.join(", ")}
										>
											<span className="text-xs text-gray-500 cursor-help">
												+{labels.length - VISIBLE_LABELS}
											</span>
										</Tooltip>
									)}
								</div>
							)}
							{/* Link type, SSID and quality moved to the Network tab. */}
						</div>
					</div>
				</div>
				<div className="flex items-center flex-shrink-0 ml-auto">
					<DropdownMenu
						label="Actions"
						tone="gray"
						items={[
							{
								label: isUpdatingPin
									? pinProgressLabel
									: device.follow_latest
										? "Pin device"
										: "Unpin device",
								description: device.follow_latest
									? "Keep its assigned target; stop following new releases"
									: "Follow the installed distribution’s latest release; this may upgrade or downgrade the device",
								icon: device.follow_latest ? (
									<Pin className="w-4 h-4" />
								) : (
									<PinOff className="w-4 h-4" />
								),
								tone: "gray",
								disabled: isUpdatingPin,
								onClick: handleTogglePin,
							},
							{
								label: "Run",
								description: "Run a command on this device",
								icon: <Terminal className="w-4 h-4" />,
								tone: "purple",
								onClick: () => setShowRunModal(true),
							},
							{
								label: "Recipe",
								description: "Apply a recipe to this device",
								icon: <ScrollText className="w-4 h-4" />,
								tone: "purple",
								onClick: () => setShowRecipeModal(true),
							},
							{
								label: "Reboot",
								description: "Restart this device",
								icon: <Power className="w-4 h-4" />,
								tone: "red",
								onClick: () => setShowRebootModal(true),
							},
							...(device.approved
								? [
										{
											label: "Revoke",
											description: "Remove approval and invalidate its token",
											icon: <ShieldOff className="w-4 h-4" />,
											tone: "red" as const,
											onClick: () => setShowRevokeModal(true),
										},
									]
								: []),
							{
								label: sshCopied ? "Copied!" : "SSH",
								description: sshCopied
									? "Copied to clipboard"
									: `Copy: sm tunnel ${getDeviceName()}`,
								icon: sshCopied ? (
									<Check className="w-4 h-4" />
								) : (
									<>
										<Terminal className="w-4 h-4" />
										<Copy className="w-3 h-3" />
									</>
								),
								tone: sshCopied ? "green" : "blue",
								// Stay open so the "Copied!" confirmation is actually visible.
								keepOpen: true,
								onClick: handleSshTunnel,
							},
							...(grafanaUrl
								? [
										{
											label: "Grafana",
											description: "Open Grafana dashboard",
											icon: (
												<>
													<BarChart3 className="w-4 h-4" />
													<ExternalLink className="w-3 h-3" />
												</>
											),
											tone: "orange" as const,
											href: grafanaUrl,
											target: "_blank",
										},
									]
								: []),
						]}
					/>
				</div>
			</div>

			{pinError && (
				<p role="alert" className="mt-3 text-sm text-red-600">
					{pinError}
				</p>
			)}

			{/* Run Command Modal */}
			<Modal
				open={showRunModal}
				onClose={() => {
					setShowRunModal(false);
					// Escape/backdrop/X bypass the Cancel button's isIssuingCommands
					// guard: don't reset while a dispatch is in flight, or the
					// eventual onError lands its banner on an already-reset form.
					if (!isIssuingCommands) resetRunCommand();
				}}
				title="Run Command"
				footer={
					<>
						<Button
							variant="soft"
							tone="gray"
							disabled={isIssuingCommands}
							onClick={() => {
								setShowRunModal(false);
								resetRunCommand();
							}}
						>
							Cancel
						</Button>
						<Button
							variant="solid"
							tone="purple"
							loading={isIssuingCommands}
							disabled={!commandIsValid(runCommandState)}
							onClick={handleRunCommand}
						>
							{isIssuingCommands ? "Sending..." : "Run Command"}
						</Button>
					</>
				}
			>
				<div className="bg-purple-50 border border-purple-200 rounded-lg p-4 mb-4">
					<div className="flex gap-3">
						<Terminal className="w-5 h-5 text-purple-600 flex-shrink-0 mt-0.5" />
						<div>
							<p className="text-purple-800 font-medium">
								Execute Command on {getDeviceName()}
							</p>
							<p className="text-purple-700 text-sm mt-1">
								The command will be queued and executed on the device when it
								checks in.
							</p>
						</div>
					</div>
				</div>

				{runCommandError && (
					<div className="bg-red-50 border border-red-200 text-red-700 text-sm rounded-lg p-3 mb-4">
						{runCommandError}
					</div>
				)}

				<div>
					<label className="block text-sm font-medium text-gray-700 mb-2">
						Command
					</label>
					<CommandFields
						command={runCommandState}
						options={BULK_COMMAND_OPTIONS}
						onChange={setRunCommandState}
						onSubmit={handleRunCommand}
						showContinueOnError={false}
					/>
				</div>
			</Modal>

			{/* Reboot Confirmation Modal */}
			<Modal
				open={showRebootModal}
				onClose={() => setShowRebootModal(false)}
				title="Reboot Device"
				footer={
					<>
						<Button
							variant="soft"
							tone="gray"
							disabled={isRebooting}
							onClick={() => setShowRebootModal(false)}
						>
							Cancel
						</Button>
						<Button
							variant="solid"
							tone="red"
							loading={isRebooting}
							onClick={handleReboot}
						>
							{isRebooting ? "Rebooting..." : "Reboot Device"}
						</Button>
					</>
				}
			>
				<div className="bg-red-50 border border-red-200 rounded-lg p-4">
					<div className="flex gap-3">
						<Power className="w-5 h-5 text-red-600 flex-shrink-0 mt-0.5" />
						<div>
							<p className="text-red-800 font-medium">
								Reboot {getDeviceName()}
							</p>
							<p className="text-red-700 text-sm mt-1">
								This will restart the device. It will be temporarily offline
								until it comes back up.
							</p>
						</div>
					</div>
				</div>
			</Modal>

			{/* Revoke Confirmation Modal */}
			<Modal
				open={showRevokeModal}
				onClose={closeRevokeModal}
				title="Revoke Device"
				footer={
					<>
						<Button
							variant="soft"
							tone="gray"
							disabled={isRevoking}
							onClick={closeRevokeModal}
						>
							Cancel
						</Button>
						<Button
							variant="solid"
							tone="red"
							loading={isRevoking}
							onClick={() => {
								setRevokeError(null);
								revokeDevice({ deviceId: device.id });
							}}
						>
							{isRevoking ? "Revoking..." : "Revoke Device"}
						</Button>
					</>
				}
			>
				<div className="bg-red-50 border border-red-200 rounded-lg p-4">
					<div className="flex gap-3">
						<ShieldOff className="w-5 h-5 text-red-600 flex-shrink-0 mt-0.5" />
						<div>
							<p className="text-red-800 font-medium">
								Revoke {getDeviceName()}
							</p>
							<p className="text-red-700 text-sm mt-1">
								This removes the device's approval and invalidates its token. It
								stops receiving commands right away and loses all API access
								within an hour. Approve it again to reconnect it.
							</p>
						</div>
					</div>
				</div>
				{revokeError && (
					<p className="mt-3 text-sm text-red-600">{revokeError}</p>
				)}
			</Modal>

			{/* Apply Recipe Modal */}
			<Modal
				open={showRecipeModal}
				onClose={closeRecipeModal}
				title="Apply Recipe"
				subtitle={`Trigger a recipe onto ${getDeviceName()}`}
				footer={
					recipeTriggered ? (
						<Button variant="solid" tone="blue" onClick={closeRecipeModal}>
							Done
						</Button>
					) : (
						<>
							<Button
								variant="soft"
								tone="gray"
								onClick={closeRecipeModal}
								disabled={isTriggeringRecipe}
							>
								Cancel
							</Button>
							<Button
								variant="solid"
								tone="purple"
								loading={isTriggeringRecipe}
								disabled={selectedRecipeId == null}
								onClick={handleTriggerRecipe}
							>
								{isTriggeringRecipe ? "Triggering..." : "Trigger Recipe"}
							</Button>
						</>
					)
				}
			>
				{recipeTriggered ? (
					<div className="bg-green-50 border border-green-200 text-green-800 text-sm rounded-lg p-4">
						Recipe triggered. The commands are queued and will run when the
						device checks in.
					</div>
				) : isLoadingRecipes ? (
					<p className="text-sm text-gray-500">Loading recipes...</p>
				) : recipes.length === 0 ? (
					<p className="text-sm text-gray-500">
						No recipes yet. Create one on the Recipes page.
					</p>
				) : (
					<div className="space-y-2 max-h-72 overflow-y-auto">
						{recipeError && (
							<div className="bg-red-50 border border-red-200 text-red-800 text-sm rounded-lg p-3">
								{recipeError}
							</div>
						)}
						{recipes.map((r) => (
							<label
								key={r.id}
								className="flex items-start gap-3 px-3 py-2 border border-gray-200 rounded-md cursor-pointer hover:bg-gray-50"
							>
								<input
									type="radio"
									name="recipe"
									className="mt-1"
									checked={selectedRecipeId === r.id}
									onChange={() => setSelectedRecipeId(r.id)}
								/>
								<div className="min-w-0">
									<p className="text-sm font-medium text-gray-900">{r.name}</p>
									{r.description && (
										<p className="text-xs text-gray-500">{r.description}</p>
									)}
									<p className="text-xs text-gray-400 mt-0.5">
										{Array.isArray(r.commands) ? r.commands.length : 0} commands
									</p>
								</div>
							</label>
						))}
					</div>
				)}
			</Modal>
		</div>
	);
};

export default DeviceHeader;
