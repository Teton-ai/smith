import { useQueryClient } from "@tanstack/react-query";
import { Badge } from "@teton/smith-ui";
import {
	Activity,
	ArrowLeft,
	CheckCircle2,
	Clock,
	FastForward,
	Loader2,
	Monitor,
	Rocket,
	XCircle,
} from "lucide-react";
import moment from "moment";
import { useEffect, useId, useState } from "react";
import { Link, useNavigate, useParams } from "react-router";
import {
	type Deployment,
	type Release,
	useApiConfirmFullRollout,
	useApiFinishNow,
	useApiGetDeploymentDevices,
	useApiGetDeploymentWaves,
	useApiGetReleaseDeployment,
	useApiGetRolloutProgress,
	useGetDistributionReleases,
	useGetRelease,
	useGetReleaseServices,
	usePromoteRelease,
} from "@/app/api-client";
import { Button } from "@/app/components/button";
import { EmergencyConfirmModal } from "@/app/components/modal";
import { RelativeTime } from "@/app/components/RelativeTime";
import { deviceStateBadge } from "@/app/utils/deploymentWaves";
import { requestErrorMessage } from "@/app/utils/release";
import { DeploymentWaves } from "./DeploymentWaves";
import {
	type DeviceServiceHealth,
	useDeploymentServiceHealth,
} from "./useDeploymentServiceHealth";

const formatClock = (date: string) =>
	new Date(date).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });

/**
 * Counts every device currently targeting the release, so canaries show as
 * updated and a device moved to another release since drops out. A yanked
 * release gets no Finish now: the API would still open its remaining waves.
 */
const StaggeredRolloutProgress = ({
	releaseId,
	yanked,
}: {
	releaseId: number;
	yanked: boolean;
}) => {
	const queryClient = useQueryClient();
	const [confirmOpen, setConfirmOpen] = useState(false);
	const [finishError, setFinishError] = useState<string | null>(null);

	const { data: progress, queryKey: progressQueryKey } =
		useApiGetRolloutProgress(releaseId, {
			query: { refetchInterval: 5000 },
		});

	const finishNowHook = useApiFinishNow({
		mutation: {
			onMutate: () => setFinishError(null),
			onSuccess: () => {
				setConfirmOpen(false);
				queryClient.invalidateQueries({ queryKey: progressQueryKey });
			},
			onError: (error) => setFinishError(requestErrorMessage(error)),
		},
	});

	// Nothing targets the release any more (superseded, or never rolled out).
	if (
		!progress ||
		progress.scheduled + progress.eligible + progress.updated === 0
	)
		return null;
	const waiting = progress.scheduled > 0;

	return (
		<div
			className={`border rounded-lg p-4 ${
				waiting ? "border-blue-200 bg-blue-50" : "border-green-200 bg-green-50"
			}`}
		>
			<div className="flex items-center space-x-2 mb-3">
				{waiting ? (
					<Clock className="w-5 h-5 text-blue-600" />
				) : (
					<CheckCircle2 className="w-5 h-5 text-green-600" />
				)}
				<h3
					className={`font-semibold ${waiting ? "text-blue-900" : "text-green-900"}`}
				>
					Phase 3: Staggered rollout
				</h3>
			</div>
			<div className="grid grid-cols-3 gap-3 mb-3">
				{[
					{ label: "Scheduled", value: progress.scheduled },
					{ label: "Eligible", value: progress.eligible },
					{ label: "Updated", value: progress.updated },
				].map(({ label, value }) => (
					<div
						key={label}
						className="bg-white border border-gray-200 rounded-lg p-3"
					>
						<div className="text-xs text-gray-500">{label}</div>
						<div className="text-xl font-semibold text-gray-900">{value}</div>
					</div>
				))}
			</div>
			<div className="text-sm text-gray-700 space-y-1">
				{waiting && progress.next_bucket_at && (
					<p>Next group opens at {formatClock(progress.next_bucket_at)}.</p>
				)}
				{progress.expected_end_at && (
					<p>
						{waiting
							? "Every device is allowed to update by"
							: "Last group opened at"}{" "}
						{formatClock(progress.expected_end_at)}.
					</p>
				)}
			</div>
			{waiting && !yanked && (
				<div className="mt-4">
					<Button
						variant="secondary"
						icon={<FastForward className="w-4 h-4" />}
						onClick={() => setConfirmOpen(true)}
					>
						Finish now
					</Button>
					{finishError && (
						<p className="mt-2 text-sm text-red-700">{finishError}</p>
					)}
				</div>
			)}
			<EmergencyConfirmModal
				open={confirmOpen}
				title={`Let all ${progress.scheduled} scheduled devices update now?`}
				confirmLabel="Finish now"
				loading={finishNowHook.isPending}
				onCancel={() => setConfirmOpen(false)}
				onConfirm={() => finishNowHook.mutate({ releaseId })}
			/>
		</div>
	);
};

const DeploymentStatusPage = () => {
	const params = useParams();
	const navigate = useNavigate();
	const releaseId = parseInt(params.id as string);
	const queryClient = useQueryClient();
	const [elapsedTime, setElapsedTime] = useState(0);
	const [promoteVersion, setPromoteVersion] = useState("");
	const promoteVersionId = useId();
	const [confirmError, setConfirmError] = useState<string | null>(null);

	const { data: release, isLoading: releaseLoading } = useGetRelease(releaseId);

	const { data: deployment, queryKey: deploymentQueryKey } =
		useApiGetReleaseDeployment(releaseId, {
			query: { refetchInterval: 5000 },
		});

	const { data: devices = [], queryKey: devicesQueryKey } =
		useApiGetDeploymentDevices(releaseId, undefined, {
			query: { refetchInterval: 5000 },
		});

	// The canary list above backs the confirmation logic; a selected rollout
	// wave only changes which devices the table shows.
	const [selectedWave, setSelectedWave] = useState<number | null>(null);
	const showingRolloutWave = selectedWave !== null && selectedWave > 0;
	const waveDevices = useApiGetDeploymentDevices(
		releaseId,
		{ wave: selectedWave ?? undefined },
		{ query: { enabled: showingRolloutWave, refetchInterval: 5000 } },
	);
	const visibleDevices = showingRolloutWave
		? (waveDevices.data ?? [])
		: devices;

	const serviceHealthQuery = useDeploymentServiceHealth(releaseId);
	const waveServiceHealthQuery = useDeploymentServiceHealth(
		releaseId,
		selectedWave ?? 0,
		showingRolloutWave,
	);
	const serviceHealth = serviceHealthQuery.data ?? [];
	const waveServiceHealth = waveServiceHealthQuery.data ?? [];
	// Until health has loaded, a missing report is unknown rather than missing.
	const visibleHealthLoaded =
		(showingRolloutWave ? waveServiceHealthQuery : serviceHealthQuery).data !==
		undefined;
	const { data: releaseServices = [] } = useGetReleaseServices(releaseId);
	const watchdogServices = releaseServices.filter(
		(service) => service.watchdog_sec != null,
	);

	const { data: distributionReleases = [] } = useGetDistributionReleases(
		release?.distribution_id as number,
		undefined,
		{
			query: {
				enabled: !!release?.distribution_id && release.release_candidate,
			},
		},
	);

	const baseVersion = release?.version?.replace(/-rc.*$/, "") ?? "";
	const alreadyPromoted = release?.release_candidate
		? distributionReleases.find(
				(r: Release) =>
					!r.release_candidate && !r.yanked && r.version === baseVersion,
			)
		: undefined;

	const groupByDevice = (health: DeviceServiceHealth[]) =>
		health.reduce(
			(acc, sh) => {
				if (!acc[sh.device_id]) acc[sh.device_id] = [];
				acc[sh.device_id].push(sh);
				return acc;
			},
			{} as Record<number, DeviceServiceHealth[]>,
		);
	const serviceHealthByDevice = groupByDevice(serviceHealth);
	const visibleHealthByDevice = showingRolloutWave
		? groupByDevice(waveServiceHealth)
		: serviceHealthByDevice;

	const loading = releaseLoading;

	useEffect(() => {
		if (!deployment) return;

		const timer = setInterval(() => {
			const start = new Date(deployment.created_at).getTime();
			const now = Date.now();
			setElapsedTime(Math.floor((now - start) / 1000));
		}, 1000);

		return () => clearInterval(timer);
	}, [deployment]);

	const formatElapsedTime = (seconds: number) => {
		const mins = Math.floor(seconds / 60);
		const secs = seconds % 60;
		return `${mins}m ${secs}s`;
	};

	// Without service health data there is nothing to check, so devices count as healthy
	const isDeviceHealthy = (deviceId: number) => {
		if (serviceHealth.length === 0) return true;
		const health = serviceHealthByDevice[deviceId];
		if (!health || health.length === 0) return false;
		return health.every((sh) => sh.active_state === "active");
	};

	// A confirmed stable rollout stays in progress until its waves finish.
	const confirmed = !!deployment?.confirmed_at;
	const rolloutInProgress = deployment?.status === "InProgress" && confirmed;

	const { data: waves = [] } = useApiGetDeploymentWaves(releaseId, {
		query: { refetchInterval: 5000 },
	});
	const waveTotals = waves.reduce(
		(acc, w) => ({
			devices: acc.devices + w.total - w.superseded,
			updated: acc.updated + w.updated,
			timedOut: acc.timedOut + w.timed_out,
		}),
		{ devices: 0, updated: 0, timedOut: 0 },
	);

	const isCanaryComplete = () => {
		if (
			!deployment ||
			deployment.status !== "InProgress" ||
			confirmed ||
			devices.length === 0
		) {
			return false;
		}
		// A selected RC device that follows latest can move on to a newer stable
		// release, so an RC is only done while its devices actually run it.
		const allUpdated = devices.every((device) =>
			release?.release_candidate
				? device.release_id === releaseId
				: device.release_id === device.target_release_id,
		);
		if (!allUpdated) return false;
		return devices.every((device) => isDeviceHealthy(device.device_id));
	};

	// Selected RC devices that follow latest can be retargeted by a later stable
	// rollout, whether or not they installed the RC. Once none are still heading
	// to it, and those still on it are healthy, there is nothing to wait for, but
	// this page can no longer verify the retargeted ones.
	const rcRetargetedCount = release?.release_candidate
		? devices.filter((device) => device.target_release_id !== releaseId).length
		: 0;
	const rcRetargeted =
		rcRetargetedCount > 0 &&
		devices.every(
			(device) =>
				device.target_release_id !== releaseId ||
				(device.release_id === releaseId && isDeviceHealthy(device.device_id)),
		);

	const confirmFullRolloutHook = useApiConfirmFullRollout({
		mutation: {
			onMutate: () => setConfirmError(null),
			onSuccess: () => {
				queryClient.invalidateQueries({ queryKey: deploymentQueryKey });
				queryClient.invalidateQueries({ queryKey: devicesQueryKey });
			},
			onError: (error) => setConfirmError(requestErrorMessage(error)),
		},
	});

	const promoteReleaseHook = usePromoteRelease({
		mutation: {
			onSuccess: (newReleaseId) => {
				navigate(`/releases/${newReleaseId}`);
			},
		},
	});

	const getStatusIcon = (status: Deployment["status"]) => {
		switch (status) {
			case "InProgress":
				return <Loader2 className="w-6 h-6 text-blue-600 animate-spin" />;
			case "Done":
				return <CheckCircle2 className="w-6 h-6 text-green-600" />;
			case "Failed":
				return <XCircle className="w-6 h-6 text-red-600" />;
			case "Canceled":
				return <XCircle className="w-6 h-6 text-gray-600" />;
			default:
				return <Clock className="w-6 h-6 text-gray-400" />;
		}
	};

	const getStatusText = (status: Deployment["status"]) => {
		switch (status) {
			case "InProgress":
				return "IN PROGRESS";
			case "Done":
				return "COMPLETED";
			case "Failed":
				return "FAILED";
			case "Canceled":
				return "CANCELED";
			default:
				return "UNKNOWN";
		}
	};

	const getStatusColor = (status: Deployment["status"]) => {
		switch (status) {
			case "InProgress":
				return "text-blue-700 bg-blue-100 border-blue-200";
			case "Done":
				return "text-green-700 bg-green-100 border-green-200";
			case "Failed":
				return "text-red-700 bg-red-100 border-red-200";
			case "Canceled":
				return "text-gray-700 bg-gray-100 border-gray-200";
			default:
				return "text-gray-700 bg-gray-100 border-gray-200";
		}
	};

	// A yanked release must not be promoted either.
	const rcPromotion =
		release?.release_candidate && !release.yanked ? (
			<div className="mt-4 p-3 bg-orange-50 border border-orange-200 rounded-lg space-y-3">
				<p className="text-sm text-orange-800">
					<strong>Release Candidate:</strong> Promote this to a stable release
					to deploy it to the whole fleet.
				</p>
				{alreadyPromoted && (
					<p className="text-sm text-orange-700">
						A stable release for this version already exists:{" "}
						<Link
							to={`/releases/${alreadyPromoted.id}`}
							className="underline font-medium"
						>
							v{alreadyPromoted.version}
						</Link>
					</p>
				)}
				<div className="flex items-end gap-2">
					<div className="flex-1">
						<label
							htmlFor={promoteVersionId}
							className="block text-xs font-medium text-gray-700 mb-1"
						>
							New release version
						</label>
						<input
							id={promoteVersionId}
							type="text"
							placeholder={release.version.replace(/-rc.*$/, "")}
							value={promoteVersion}
							onChange={(e) => setPromoteVersion(e.target.value)}
							className="w-full px-2.5 py-1.5 text-sm bg-white text-gray-900 border border-gray-300 rounded-md focus:ring-blue-500 focus:border-blue-500 placeholder:text-gray-400"
						/>
					</div>
					<Button
						loading={promoteReleaseHook.isPending}
						disabled={!promoteVersion.trim()}
						icon={
							!promoteReleaseHook.isPending ? (
								<Rocket className="w-4 h-4" />
							) : undefined
						}
						onClick={() => {
							promoteReleaseHook.mutate({
								releaseId,
								data: { version: promoteVersion.trim() },
							});
						}}
					>
						{promoteReleaseHook.isPending
							? "Promoting..."
							: "Promote to Release"}
					</Button>
				</div>
			</div>
		) : null;

	if (loading) {
		return (
			<div className="flex items-center justify-center h-32">
				<div className="text-gray-500 text-sm">Loading...</div>
			</div>
		);
	}

	if (!release) {
		return (
			<div className="flex items-center justify-center h-32">
				<div className="text-red-500 text-sm">Error: Release not found</div>
			</div>
		);
	}

	return (
		<div className="flex-1 overflow-y-auto px-4 sm:px-6 lg:px-8 py-6 space-y-6">
			<div className="flex items-center space-x-4">
				<Link
					to={`/releases/${releaseId}`}
					className="flex items-center space-x-2 text-gray-600 hover:text-gray-900 transition-colors"
				>
					<ArrowLeft className="w-4 h-4" />
					<span className="text-sm font-medium">Back to Release</span>
				</Link>
			</div>

			<div className="bg-white rounded-lg border border-gray-200 p-6">
				<div className="flex items-start justify-between mb-6">
					<div>
						<h1 className="text-2xl font-bold text-gray-900 mb-2">
							Deploying Release v{release.version}
						</h1>
						<div className="flex items-center space-x-4 text-sm text-gray-600">
							<span>{release.distribution_name}</span>
							<span className="px-2 py-1 text-xs font-medium bg-gray-100 text-gray-700 rounded-full">
								{release.distribution_architecture.toUpperCase()}
							</span>
						</div>
					</div>
					{deployment && (
						<div className="flex items-center space-x-2">
							{getStatusIcon(deployment.status)}
							<span
								className={`px-3 py-1 text-sm font-semibold rounded-full border ${getStatusColor(deployment.status)}`}
							>
								{getStatusText(deployment.status)}
							</span>
						</div>
					)}
				</div>

				{deployment && (
					<>
						<div className="mb-6 flex items-center space-x-6 text-sm text-gray-600">
							<div className="flex items-center space-x-2">
								<Clock className="w-4 h-4" />
								<span>
									Started <RelativeTime date={deployment.created_at} />
								</span>
							</div>
							{deployment.status === "InProgress" && (
								<div className="flex items-center space-x-2">
									<Activity className="w-4 h-4" />
									<span>Elapsed: {formatElapsedTime(elapsedTime)}</span>
								</div>
							)}
							{deployment.status === "Done" && (
								<div className="flex items-center space-x-2">
									<CheckCircle2 className="w-4 h-4 text-green-600" />
									<span>
										Completed in{" "}
										{formatElapsedTime(
											Math.floor(
												(new Date(deployment.updated_at).getTime() -
													new Date(deployment.created_at).getTime()) /
													1000,
											),
										)}
									</span>
								</div>
							)}
						</div>

						<div className="space-y-4">
							<div
								className={`border rounded-lg p-4 ${
									deployment.status === "InProgress"
										? "border-blue-200 bg-blue-50"
										: deployment.status === "Done"
											? "border-green-200 bg-green-50"
											: "border-gray-200 bg-gray-50"
								}`}
							>
								<div className="flex items-center justify-between mb-3">
									<div className="flex items-center space-x-2">
										<Rocket
											className={`w-5 h-5 ${
												deployment.status === "InProgress"
													? "text-blue-600"
													: deployment.status === "Done"
														? "text-green-600"
														: "text-gray-600"
											}`}
										/>
										<h3
											className={`font-semibold ${
												deployment.status === "InProgress"
													? "text-blue-900"
													: deployment.status === "Done"
														? "text-green-900"
														: "text-gray-900"
											}`}
										>
											{rolloutInProgress
												? "Rollout in Progress"
												: deployment.status === "InProgress"
													? "Deployment in Progress"
													: deployment.status === "Done"
														? "Deployment Complete"
														: "Deployment Status"}
										</h3>
									</div>
								</div>
								<div
									className={`text-sm ${
										deployment.status === "InProgress"
											? "text-blue-800"
											: deployment.status === "Done"
												? "text-green-800"
												: "text-gray-800"
									}`}
								>
									{rolloutInProgress && (
										<div className="space-y-2">
											<p className="font-medium">Full rollout confirmed</p>
											<p>
												The canaries passed and the rest of the fleet is
												updating in waves. The deployment completes once every
												online device has updated, or{" "}
												{deployment.times_out_at
													? `at ${moment(deployment.times_out_at).format("HH:mm")} (${moment(deployment.times_out_at).fromNow()})`
													: "at its timeout"}
												. Devices that haven't updated by then are marked as
												timed out; they keep their target and update when they
												can.
											</p>
										</div>
									)}
									{deployment.status === "InProgress" && !confirmed && (
										<div className="space-y-2">
											<p className="font-medium">
												{release.release_candidate
													? "Release Candidate Deployment"
													: "Phase 1: Canary Deployment"}
											</p>
											{isCanaryComplete() || rcRetargeted ? (
												<>
													<p>
														{rcRetargeted
															? `${rcRetargetedCount} of ${devices.length} selected devices were retargeted away from this release candidate, so this page can't confirm it updated and stayed healthy on them.`
															: release.release_candidate
																? "All selected devices have been successfully updated!"
																: "All canary devices have been successfully updated!"}
													</p>
													{release.release_candidate
														? rcPromotion
														: !release.yanked && (
																<div className="mt-4">
																	<Button
																		loading={confirmFullRolloutHook.isPending}
																		icon={
																			!confirmFullRolloutHook.isPending ? (
																				<CheckCircle2 className="w-4 h-4" />
																			) : undefined
																		}
																		onClick={() => {
																			confirmFullRolloutHook.mutate({
																				releaseId,
																			});
																		}}
																	>
																		{confirmFullRolloutHook.isPending
																			? "Confirming..."
																			: "Confirm Full Rollout"}
																	</Button>
																	{confirmError && (
																		<p className="mt-2 text-sm text-red-700">
																			{confirmError}
																		</p>
																	)}
																</div>
															)}
												</>
											) : (
												<>
													<p>
														{release.release_candidate
															? "Deploying to the selected devices."
															: "Deploying to ~10 recently active devices. Please confirm full rollout once all canary devices have successfully updated."}
													</p>
													<div className="mt-3 flex items-center space-x-2">
														<Loader2 className="w-4 h-4 animate-spin" />
														<span>Waiting for devices to update...</span>
													</div>
												</>
											)}
										</div>
									)}
									{deployment.status === "Done" && (
										<div className="space-y-2">
											<p className="font-medium">
												{waveTotals.updated} of {waveTotals.devices} devices
												updated to v{release.version}
												{waveTotals.timedOut > 0 &&
													`, ${waveTotals.timedOut} timed out`}
												.
											</p>
											{waveTotals.timedOut > 0 && (
												<p>
													Timed out devices hadn't updated when the deployment
													completed. They keep their target and update when they
													can, but this result doesn't change.
												</p>
											)}
											{rcPromotion}
										</div>
									)}
									{deployment.status === "Failed" && (
										<div className="space-y-2">
											<p className="font-medium">Deployment failed</p>
											<p>
												The deployment encountered an error. Please check the
												device logs for more information.
											</p>
										</div>
									)}
								</div>
							</div>

							{deployment.status === "InProgress" &&
								!confirmed &&
								!isCanaryComplete() &&
								!release.release_candidate && (
									<div className="border border-gray-200 bg-gray-50 rounded-lg p-4">
										<div className="flex items-center space-x-2 mb-3">
											<Clock className="w-5 h-5 text-gray-600" />
											<h3 className="font-semibold text-gray-900">
												Phase 2: Full Rollout
											</h3>
										</div>
										<p className="text-sm text-gray-700">
											Waiting for canary deployment to complete. You will need
											to manually confirm to proceed with full rollout.
										</p>
									</div>
								)}
							{rolloutInProgress && (
								<StaggeredRolloutProgress
									releaseId={releaseId}
									yanked={release.yanked}
								/>
							)}
						</div>

						{deployment.status === "InProgress" && (
							<div className="mt-6 p-4 bg-yellow-50 border border-yellow-200 rounded-lg">
								<p className="text-sm text-yellow-800">
									<strong>Note:</strong> This page will automatically refresh
									every 5 seconds to show the latest status.{" "}
									{isCanaryComplete()
										? release.release_candidate
											? "All selected devices are running this release candidate."
											: "Please confirm full rollout to proceed."
										: "You can safely navigate away and return later."}
								</p>
							</div>
						)}

						<div className="mt-6">
							<DeploymentWaves
								releaseId={releaseId}
								releaseCandidate={release.release_candidate}
								selectedWave={selectedWave}
								onSelectWave={(wave) =>
									setSelectedWave(wave === selectedWave ? null : wave)
								}
							/>
						</div>

						{(visibleDevices.length > 0 || showingRolloutWave) && (
							<div className="mt-6">
								<div className="flex items-center space-x-2 mb-4">
									<Monitor className="w-5 h-5 text-gray-700" />
									<h3 className="font-semibold text-gray-900">
										{showingRolloutWave
											? `Wave ${selectedWave} Devices`
											: "Deployment Devices"}{" "}
										({visibleDevices.length})
									</h3>
									{selectedWave !== null && (
										<button
											type="button"
											className="ml-auto text-sm text-blue-700 hover:underline"
											onClick={() => setSelectedWave(null)}
										>
											Clear selection
										</button>
									)}
								</div>
								{showingRolloutWave && visibleDevices.length === 0 && (
									<p className="text-sm text-gray-600">
										{waveDevices.isPending
											? "Loading devices..."
											: waveDevices.isError
												? "Could not load wave devices."
												: "No devices in this wave."}
									</p>
								)}
								<div className="bg-white border border-gray-200 rounded-lg overflow-hidden">
									<table className="min-w-full divide-y divide-gray-200">
										<thead className="bg-gray-50">
											<tr>
												<th className="px-4 py-3 text-left text-xs font-medium text-gray-500 uppercase tracking-wider">
													Serial Number
												</th>
												<th className="px-4 py-3 text-left text-xs font-medium text-gray-500 uppercase tracking-wider">
													Labels
												</th>
												<th className="px-4 py-3 text-left text-xs font-medium text-gray-500 uppercase tracking-wider">
													Status
												</th>
												<th className="px-4 py-3 text-left text-xs font-medium text-gray-500 uppercase tracking-wider">
													Services
												</th>
												<th className="px-4 py-3 text-left text-xs font-medium text-gray-500 uppercase tracking-wider">
													Last Ping
												</th>
												<th className="px-4 py-3 text-left text-xs font-medium text-gray-500 uppercase tracking-wider">
													Added
												</th>
											</tr>
										</thead>
										<tbody className="bg-white divide-y divide-gray-200">
											{visibleDevices.map((device) => {
												const badge = deviceStateBadge(device.state);
												return (
													<tr
														key={device.device_id}
														className="hover:bg-gray-50"
													>
														<td className="px-4 py-3 text-sm font-mono text-gray-900">
															{device.serial_number}
														</td>
														<td className="px-4 py-3 text-sm">
															{device.labels &&
															Object.keys(device.labels).length > 0 ? (
																<div className="flex flex-wrap gap-1">
																	{Object.entries(device.labels).map(
																		([key, value]) => (
																			<code
																				key={key}
																				className="px-1.5 py-0.5 text-xs font-mono rounded border bg-gray-100 text-gray-700 border-gray-200"
																			>
																				{key}={value}
																			</code>
																		),
																	)}
																</div>
															) : (
																<span className="text-xs text-gray-400">-</span>
															)}
														</td>
														<td className="px-4 py-3 text-sm">
															<Badge variant={badge.variant} pill>
																{badge.label}
															</Badge>
														</td>
														<td className="px-4 py-3 text-sm">
															{(() => {
																const health =
																	visibleHealthByDevice[device.device_id] ?? [];
																// Once on the release, a watchdog service without a
																// report counts as unhealthy, so name it.
																const unreported =
																	visibleHealthLoaded &&
																	device.release_id === releaseId
																		? watchdogServices.filter(
																				(service) =>
																					!health.some(
																						(sh) =>
																							sh.release_service_id ===
																							service.id,
																					),
																			)
																		: [];
																if (
																	health.length === 0 &&
																	unreported.length === 0
																)
																	return (
																		<span className="text-xs text-gray-400">
																			--
																		</span>
																	);
																return (
																	<div className="flex flex-wrap gap-1">
																		{health.map((sh) => {
																			const isHealthy =
																				sh.active_state === "active";
																			return (
																				<span
																					key={sh.release_service_id}
																					className={`inline-flex items-center px-1.5 py-0.5 rounded text-xs font-medium ${
																						isHealthy
																							? "bg-green-100 text-green-700"
																							: "bg-red-100 text-red-700"
																					}`}
																					title={`${sh.service_name}: ${sh.active_state}, restarts: ${sh.n_restarts}`}
																				>
																					{sh.service_name}
																					{sh.n_restarts > 0 && (
																						<span className="ml-1 opacity-75">
																							({sh.n_restarts})
																						</span>
																					)}
																				</span>
																			);
																		})}
																		{unreported.map((service) => (
																			<Badge key={service.id}>
																				{service.service_name}: no report
																			</Badge>
																		))}
																	</div>
																);
															})()}
														</td>
														<td className="px-4 py-3 text-sm text-gray-600">
															{device.last_ping ? (
																<RelativeTime date={device.last_ping} />
															) : (
																"Never"
															)}
														</td>
														<td className="px-4 py-3 text-sm text-gray-600">
															<RelativeTime date={device.added_at} />
														</td>
													</tr>
												);
											})}
										</tbody>
									</table>
								</div>
							</div>
						)}
					</>
				)}

				{!deployment && (
					<div className="text-center py-8">
						<p className="text-gray-500">
							No deployment found for this release.
						</p>
					</div>
				)}
			</div>
		</div>
	);
};

export default DeploymentStatusPage;
