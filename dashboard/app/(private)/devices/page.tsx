import { useAuth0 } from "@auth0/auth0-react";
import { useInfiniteQuery, useQueryClient } from "@tanstack/react-query";
import { AlertBanner, Button, LabelChip, Select, Toast } from "@teton/smith-ui";
import { isAxiosError } from "axios";
import {
	AlertTriangle,
	Calendar,
	CheckCircle,
	ChevronDown,
	ChevronsUpDown,
	ChevronUp,
	Cpu,
	GitBranch,
	Layers,
	Loader2,
	Search,
	Tag,
	Terminal,
	User,
	X,
	XCircle,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { Link, useLocation, useNavigate, useSearchParams } from "react-router";
import {
	BULK_COMMAND_OPTIONS,
	buildCommand,
	CommandFields,
	commandIsValid,
	getCommandErrorMessage,
	useCommandForm,
} from "@/app/(private)/commands/shared";
import { DevicePinBadge } from "@/app/components/DevicePinBadge";
import LabelAutocomplete from "@/app/components/LabelAutocomplete";
import { EmergencyConfirmModal, Modal } from "@/app/components/modal";
import NetworkQualityIndicator from "@/app/components/NetworkQualityIndicator";
import { RelativeTime } from "@/app/components/RelativeTime";
import { bulkEditTarget } from "@/app/utils/deviceSettings";
import {
	type Device,
	type DistributionRolloutStats,
	GetDevicesOrder,
	GetDevicesSort,
	getGetDevicesInfiniteQueryKey,
	type RegistrationAccess,
	type Release,
	useApiGetStaggerPolicy,
	useApproveDevice,
	useGetDistributionRollouts,
	useGetRecipes,
	useGetRegistrationAccess,
	useGetReleases,
	useIssueCommandsToDevices,
	useRejectDevice,
	useUpdateDevicesTargetRelease,
} from "../../api-client";
import { useClientMutatorWithTotal } from "../../api-client-mutator";
import { isStableRelease } from "../../utils/release";
import {
	ReachabilityCell,
	UPTIME_RANGES,
	type UptimeRange,
} from "./[serial]/uptime";
import {
	BulkApplySettingsModal,
	BulkEditSettingsModal,
} from "./SettingsModals";

const Tooltip = ({
	children,
	content,
	forcePosition,
	className = "",
}: {
	children: React.ReactNode;
	content: string;
	// Auto "top" placement gets clipped by an overflow-hidden ancestor near the top of a page.
	forcePosition?: "bottom";
	// e.g. "relative z-10", to win stacking against a sibling overlay.
	className?: string;
}) => {
	const [isVisible, setIsVisible] = useState(false);
	const [position, setPosition] = useState<"top" | "right">("top");
	const containerRef = useRef<HTMLDivElement>(null);

	const handleMouseEnter = () => {
		setIsVisible(true);
		if (containerRef.current) {
			const rect = containerRef.current.getBoundingClientRect();

			// If tooltip would be cut off on the left side, position it to the right
			if (rect.left < 150) {
				setPosition("right");
			} else {
				setPosition("top");
			}
		}
	};

	const effectivePosition = forcePosition ?? position;

	return (
		<div
			ref={containerRef}
			className={`relative inline-block ${className}`}
			onMouseEnter={handleMouseEnter}
			onMouseLeave={() => setIsVisible(false)}
		>
			{children}
			{isVisible &&
				(effectivePosition === "top" ? (
					<div className="absolute bottom-full left-1/2 transform -translate-x-1/2 mb-2 px-2 py-1 text-xs normal-case text-white bg-gray-800 rounded shadow-lg whitespace-nowrap z-50">
						{content}
						<div className="absolute top-full left-1/2 transform -translate-x-1/2 w-0 h-0 border-l-4 border-r-4 border-t-4 border-l-transparent border-r-transparent border-t-gray-800"></div>
					</div>
				) : effectivePosition === "bottom" ? (
					<div className="absolute top-full left-1/2 transform -translate-x-1/2 mt-2 px-2 py-1 text-xs normal-case text-white bg-gray-800 rounded shadow-lg whitespace-nowrap z-50">
						{content}
						<div className="absolute bottom-full left-1/2 transform -translate-x-1/2 w-0 h-0 border-l-4 border-r-4 border-b-4 border-l-transparent border-r-transparent border-b-gray-800"></div>
					</div>
				) : (
					<div className="absolute left-full top-1/2 transform -translate-y-1/2 ml-2 px-2 py-1 text-xs normal-case text-white bg-gray-800 rounded shadow-lg whitespace-nowrap z-50">
						{content}
						<div className="absolute right-full top-1/2 transform -translate-y-1/2 w-0 h-0 border-t-4 border-b-4 border-r-4 border-t-transparent border-b-transparent border-r-gray-800"></div>
					</div>
				))}
		</div>
	);
};

const DeviceSkeleton = () => (
	<div className="px-4 py-3 animate-pulse">
		<div className="grid grid-cols-8 gap-4 items-center">
			<div className="col-span-2">
				<div className="flex items-center space-x-3">
					<div className="w-4 h-4 bg-gray-300 rounded flex-shrink-0"></div>
					<div className="min-w-0 flex-1">
						<div className="flex items-center space-x-2">
							<div className="w-2 h-2 bg-gray-300 rounded-full flex-shrink-0"></div>
							<div className="h-4 bg-gray-300 rounded w-32"></div>
						</div>
						<div className="h-3 bg-gray-200 rounded w-24 mt-1"></div>
					</div>
				</div>
			</div>

			<div className="col-span-2">
				<div className="flex gap-1">
					<div className="h-5 bg-gray-300 rounded-full w-16"></div>
					<div className="h-5 bg-gray-300 rounded-full w-16"></div>
				</div>
			</div>

			<div className="col-span-2">
				<div className="flex items-center space-x-2">
					<div className="w-4 h-3 bg-gray-300 rounded-sm flex-shrink-0"></div>
					<div className="h-4 bg-gray-300 rounded w-20"></div>
				</div>
			</div>

			<div className="col-span-1">
				<div className="h-4 bg-gray-300 rounded w-20"></div>
			</div>

			<div className="col-span-1">
				<div className="flex items-center space-x-1">
					<div className="w-3 h-3 bg-gray-300 rounded flex-shrink-0"></div>
					<div className="h-3 bg-gray-300 rounded w-12"></div>
				</div>
			</div>
		</div>
	</div>
);

const LoadingSkeleton = () => (
	<div className="divide-y divide-gray-200">
		{Array.from({ length: 6 }, (_, i) => (
			<DeviceSkeleton key={i} />
		))}
	</div>
);

const SortableHeader = ({
	label,
	field,
	activeField,
	direction,
	onSort,
}: {
	label: string;
	field: GetDevicesSort;
	activeField: GetDevicesSort | null;
	direction: GetDevicesOrder;
	onSort: (field: GetDevicesSort) => void;
}) => {
	// Computed once so the tooltip text and chevron below stay in sync.
	const sortState: "none" | "asc" | "desc" =
		activeField !== field
			? "none"
			: direction === GetDevicesOrder.asc
				? "asc"
				: "desc";
	const tooltipContent =
		sortState === "asc"
			? "Sort descending"
			: sortState === "desc"
				? "Clear sort"
				: "Sort ascending";

	return (
		<div className="justify-self-start">
			<Tooltip content={tooltipContent} forcePosition="bottom">
				<button
					type="button"
					onClick={() => onSort(field)}
					className="flex items-center gap-1 hover:text-gray-700 cursor-pointer"
				>
					{label}
					{sortState === "asc" && (
						<ChevronUp className="w-3.5 h-3.5 text-blue-600" />
					)}
					{sortState === "desc" && (
						<ChevronDown className="w-3.5 h-3.5 text-blue-600" />
					)}
					{sortState === "none" && (
						<ChevronsUpDown className="w-3.5 h-3.5 text-gray-300" />
					)}
				</button>
			</Tooltip>
		</div>
	);
};

const PAGE_SIZE = 100;

const DevicesPage = () => {
	const { isAuthenticated } = useAuth0();
	const navigate = useNavigate();
	const location = useLocation();
	const [searchParams] = useSearchParams();
	const queryClient = useQueryClient();
	const [searchTerm, setSearchTerm] = useState("");
	const [debouncedSearchTerm, setDebouncedSearchTerm] = useState("");
	const [showOutdatedOnly, setShowOutdatedOnly] = useState(false);
	const [showPendingApproval, setShowPendingApproval] = useState(false);
	const [showServiceDown, setShowServiceDown] = useState(false);
	const [labelFilters, setLabelFilters] = useState<string[]>([]);
	const [onlineStatusFilter, setOnlineStatusFilter] = useState<
		"all" | "online" | "offline"
	>("all");
	const [isSearching, setIsSearching] = useState(false);
	const [releaseFilter, setReleaseFilter] = useState<number | undefined>(
		undefined,
	);
	const [distributionFilter, setDistributionFilter] = useState<
		number | undefined
	>(undefined);
	const [showReleaseDropdown, setShowReleaseDropdown] = useState(false);
	const [releaseSearchQuery, setReleaseSearchQuery] = useState("");
	const releaseDropdownRef = useRef<HTMLDivElement>(null);
	const sentinelRef = useRef<HTMLDivElement>(null);
	const searchInputRef = useRef<HTMLInputElement>(null);

	const [reachabilityRange, setReachabilityRange] = useState<UptimeRange>("7d");

	const [sortField, setSortField] = useState<GetDevicesSort | null>(null);
	const [sortDirection, setSortDirection] = useState<GetDevicesOrder>(
		GetDevicesOrder.asc,
	);

	// Bulk deploy state
	const [selectedDeviceIds, setSelectedDeviceIds] = useState<Set<number>>(
		new Set(),
	);
	const [showBulkDeployModal, setShowBulkDeployModal] = useState(false);
	const [showBulkEditSettings, setShowBulkEditSettings] = useState(false);
	const [showBulkApplySettings, setShowBulkApplySettings] = useState(false);
	const [showAllAtOnceConfirm, setShowAllAtOnceConfirm] = useState(false);
	// Which bulk deploy button was used, so only that one shows the spinner.
	const [bulkDeployMode, setBulkDeployMode] = useState<
		"staggered" | "allAtOnce"
	>("staggered");
	const [selectedReleaseId, setSelectedReleaseId] = useState<
		number | undefined
	>(undefined);
	const [bulkDeployReleaseSearch, setBulkDeployReleaseSearch] = useState("");
	// Bulk command state
	const [showBulkCommandModal, setShowBulkCommandModal] = useState(false);
	const {
		command: bulkCommand,
		setCommand: setBulkCommand,
		error: bulkCommandError,
		setError: setBulkCommandError,
		reset: resetBulkCommand,
	} = useCommandForm("Ping");
	const [bulkCommandMode, setBulkCommandMode] = useState<"custom" | "recipe">(
		"custom",
	);
	const [selectedRecipeId, setSelectedRecipeId] = useState<number | null>(null);
	const resetBulkCommandForm = () => {
		resetBulkCommand();
		setBulkCommandMode("custom");
		setSelectedRecipeId(null);
	};
	const {
		data: recipes = [],
		isLoading: isLoadingRecipes,
		isError: isRecipesError,
	} = useGetRecipes();
	const selectedRecipe = recipes.find((r) => r.id === selectedRecipeId) ?? null;

	// Approval state
	const [approveModalDevice, setApproveModalDevice] = useState<Device | null>(
		null,
	);
	const [selectedDistribution, setSelectedDistribution] = useState<
		string | null
	>(null);
	const [toast, setToast] = useState<{
		message: string;
		type: "success" | "error";
	} | null>(null);

	// Toast auto-dismiss
	useEffect(() => {
		if (toast) {
			const timer = setTimeout(() => setToast(null), 3000);
			return () => clearTimeout(timer);
		}
	}, [toast]);

	const approveDeviceHook = useApproveDevice();
	const { data: registrationAccess } = useGetRegistrationAccess();
	const rejectDeviceHook = useRejectDevice();

	const deviceFilterParams = useMemo(
		() => ({
			labels: labelFilters.length > 0 ? labelFilters : undefined,
			online:
				onlineStatusFilter === "online"
					? true
					: onlineStatusFilter === "offline"
						? false
						: undefined,
			search: debouncedSearchTerm.trim() || undefined,
			outdated: showOutdatedOnly || undefined,
			approved: showPendingApproval ? false : undefined,
			service_not_running: showServiceDown || undefined,
			release_id: releaseFilter,
			distribution_id: distributionFilter,
			sort: sortField ?? undefined,
			order: sortField ? sortDirection : undefined,
			limit: PAGE_SIZE,
		}),
		[
			labelFilters,
			onlineStatusFilter,
			debouncedSearchTerm,
			showOutdatedOnly,
			showPendingApproval,
			showServiceDown,
			releaseFilter,
			distributionFilter,
			sortField,
			sortDirection,
		],
	);

	const devicesQueryKey = useMemo(
		() => getGetDevicesInfiniteQueryKey(deviceFilterParams),
		[deviceFilterParams],
	);

	// Hand-rolled rather than `useGetDevicesInfinite`: the generated queryFn
	// ignores `pageParam` (so every page would refetch offset 0) and drops
	// response headers, which is where the filtered total lives.
	const fetchDevicesPage = useClientMutatorWithTotal<Device[]>();
	const {
		data: devicesData,
		isLoading: loading,
		fetchNextPage,
		hasNextPage,
		isFetchingNextPage,
	} = useInfiniteQuery({
		queryKey: devicesQueryKey,
		enabled: isAuthenticated,
		initialPageParam: 0,
		queryFn: ({ pageParam, signal }) =>
			fetchDevicesPage({
				url: "/devices",
				method: "GET",
				params: { ...deviceFilterParams, offset: pageParam },
				signal,
			}),
		getNextPageParam: (lastPage, allPages) => {
			if (!lastPage || lastPage.data.length < PAGE_SIZE) return undefined;
			const loaded = allPages.length * PAGE_SIZE;
			// Saves one empty request when the total lands on a page boundary.
			if (lastPage.total != null && loaded >= lastPage.total) return undefined;
			return loaded;
		},
	});

	const filteredDevices = useMemo(
		() =>
			(devicesData?.pages || [])
				.map((page) => page?.data)
				.filter((page): page is Device[] => Array.isArray(page))
				.flat()
				.filter(
					(d): d is Device => d != null && typeof d === "object" && "id" in d,
				),
		[devicesData],
	);

	// Every page carries the same filter-wide total; the first one is enough.
	const totalDeviceCount = devicesData?.pages?.[0]?.total ?? null;

	// Infinite scroll: trigger fetchNextPage whenever the sentinel is visible
	// and there are more pages to load. Re-runs when hasNextPage changes so
	// that if the sentinel is already in view after the first page loads, we
	// still kick off the next fetch.
	useEffect(() => {
		const sentinel = sentinelRef.current;
		if (!sentinel || !hasNextPage || isFetchingNextPage) return;

		const observer = new IntersectionObserver(
			(entries) => {
				if (entries[0].isIntersecting) {
					fetchNextPage();
				}
			},
			{ threshold: 0.1 },
		);
		observer.observe(sentinel);
		return () => observer.disconnect();
	}, [hasNextPage, isFetchingNextPage, fetchNextPage]);

	// Fetch all releases
	const { data: allReleases = [] } = useGetReleases();

	// Group stable releases by distribution for the approve modal
	const approvalDistributionMap = useMemo(() => {
		const grouped: Record<
			string,
			{ id: number; latestRelease: Release; count: number }
		> = {};
		const sorted = [...allReleases]
			.filter((r) => isStableRelease(r))
			.sort(
				(a, b) =>
					new Date(b.created_at).getTime() - new Date(a.created_at).getTime(),
			);
		for (const release of sorted) {
			const distName = release.distribution_name || "Unknown";
			if (!grouped[distName]) {
				grouped[distName] = {
					id: release.distribution_id,
					latestRelease: release,
					count: 1,
				};
			} else {
				grouped[distName].count++;
			}
		}
		return grouped;
	}, [allReleases]);

	const selectedApprovalRelease = selectedDistribution
		? approvalDistributionMap[selectedDistribution]?.latestRelease
		: null;

	// Fetch distribution rollouts to filter out empty distributions
	const {
		data: distributionRollouts = new Map<number, DistributionRolloutStats>(),
	} = useGetDistributionRollouts({
		query: {
			select: (data) => {
				return data.reduce((prev, curr) => {
					prev.set(curr.distribution_id, curr);
					return prev;
				}, new Map<number, DistributionRolloutStats>());
			},
		},
	});

	// Group releases by distribution for the dropdown
	const releasesByDistribution = useMemo(() => {
		const grouped: Record<string, { id: number; releases: Release[] }> = {};
		allReleases.forEach((release: Release) => {
			const distName = release.distribution_name || "Unknown";
			if (!grouped[distName]) {
				grouped[distName] = { id: release.distribution_id, releases: [] };
			}
			grouped[distName].releases.push(release);
		});
		// Sort releases within each distribution by version (newest first)
		Object.keys(grouped).forEach((distName) => {
			grouped[distName].releases.sort(
				(a, b) =>
					new Date(b.created_at).getTime() - new Date(a.created_at).getTime(),
			);
		});
		// Filter out distributions that only have draft releases (no published releases)
		// AND filter out distributions with 0 devices
		const filteredGrouped: Record<string, { id: number; releases: Release[] }> =
			{};
		Object.entries(grouped).forEach(([distName, data]) => {
			const hasPublishedRelease = data.releases.some((r) => !r.draft);
			const rollout = distributionRollouts.get(data.id);
			const hasDevices = rollout && (rollout.total_devices || 0) > 0;
			if (hasPublishedRelease && hasDevices) {
				filteredGrouped[distName] = data;
			}
		});
		return filteredGrouped;
	}, [allReleases, distributionRollouts]);

	// Get the selected release info for display
	const selectedRelease = useMemo(() => {
		if (releaseFilter == null) return null;
		return allReleases.find((r: Release) => r.id === releaseFilter) || null;
	}, [releaseFilter, allReleases]);

	// Get the selected distribution name for display
	const selectedDistributionName = useMemo(() => {
		if (distributionFilter == null) return null;
		for (const [distName, data] of Object.entries(releasesByDistribution)) {
			if (data.id === distributionFilter) {
				return distName;
			}
		}
		return null;
	}, [distributionFilter, releasesByDistribution]);

	// Sort distributions by latest release date (newest first)
	const sortedDistributions = useMemo(() => {
		return Object.entries(releasesByDistribution)
			.map(([distName, data]) => ({
				name: distName,
				id: data.id,
				releases: data.releases,
				latestReleaseDate: data.releases[0]?.created_at || "",
			}))
			.sort(
				(a, b) =>
					new Date(b.latestReleaseDate).getTime() -
					new Date(a.latestReleaseDate).getTime(),
			);
	}, [releasesByDistribution]);

	// State for expanded distributions in the dropdown
	const [expandedDistributions, setExpandedDistributions] = useState<
		Set<number>
	>(new Set());

	// Bulk deploy: Get selected devices and validate distribution
	const selectedDevices = useMemo(() => {
		return filteredDevices.filter((d) => selectedDeviceIds.has(d.id));
	}, [filteredDevices, selectedDeviceIds]);

	const distributionIds = useMemo(() => {
		return new Set(
			selectedDevices
				.map((d) => d.release?.distribution_id)
				.filter((id): id is number => id != null),
		);
	}, [selectedDevices]);

	const hasMixedDistributions = distributionIds.size > 1;

	const availableReleasesForBulkDeploy = useMemo(() => {
		if (hasMixedDistributions || distributionIds.size === 0) return [];
		const distId = Array.from(distributionIds)[0];
		return allReleases.filter(
			(r: Release) => r.distribution_id === distId && !r.draft && !r.yanked,
		);
	}, [allReleases, distributionIds, hasMixedDistributions]);

	// Bulk deploy mutation
	const { mutate: updateDevicesRelease, isPending: isDeploying } =
		useUpdateDevicesTargetRelease({
			mutation: {
				onSuccess: () => {
					setShowBulkDeployModal(false);
					setShowAllAtOnceConfirm(false);
					setSelectedDeviceIds(new Set());
					setSelectedReleaseId(undefined);
				},
				onError: (error) => {
					console.error("Failed to deploy:", error);
				},
			},
		});

	const handleBulkDeploy = (allAtOnce: boolean) => {
		if (!selectedReleaseId) return;
		setBulkDeployMode(allAtOnce ? "allAtOnce" : "staggered");
		updateDevicesRelease({
			data: {
				target_release_id: selectedReleaseId,
				devices: Array.from(selectedDeviceIds),
				all_at_once: allAtOnce,
			},
		});
	};

	// The API decides whether a bulk deploy is staggered; this only explains it.
	const { data: staggerPolicy, isLoading: staggerPolicyLoading } =
		useApiGetStaggerPolicy(
			{ device_count: selectedDeviceIds.size },
			{ query: { enabled: showBulkDeployModal } },
		);
	const bulkDeployStaggered = staggerPolicy?.staggered ?? false;
	const deployingStaggered = isDeploying && bulkDeployMode === "staggered";
	// Wait for the policy so the stagger notice is on screen before anyone submits.
	const bulkDeployDisabled =
		!selectedReleaseId ||
		hasMixedDistributions ||
		distributionIds.size === 0 ||
		staggerPolicyLoading;

	// The variant actually dispatched, captured at submit time: `onError` fires
	// after the form may have been edited (or reset by closing the modal), so
	// reading `bulkCommand.variant` there could name the wrong command.
	const submittedBulkVariantRef = useRef(bulkCommand.variant);

	// Bulk command mutation
	const { mutate: issueCommands, isPending: isIssuingCommands } =
		useIssueCommandsToDevices({
			mutation: {
				onSuccess: (receipt) => {
					setShowBulkCommandModal(false);
					setSelectedDeviceIds(new Set());
					resetBulkCommandForm();
					navigate(`/commands?id=${receipt.uuid}`);
				},
				onError: (error) => {
					console.error("Failed to issue commands:", error);
					setBulkCommandError(
						getCommandErrorMessage(error, submittedBulkVariantRef.current),
					);
				},
			},
		});

	// Recipe mode has no single command variant, so errors use the generic
	// getCommandErrorMessage branch rather than a per-variant one (e.g. FreeForm's).
	const isBulkCommandValid =
		bulkCommandMode === "recipe"
			? selectedRecipe != null && !isLoadingRecipes && !isRecipesError
			: commandIsValid(bulkCommand);

	const handleBulkCommand = () => {
		if (!isBulkCommandValid || isIssuingCommands) return;

		setBulkCommandError(null);

		if (bulkCommandMode === "recipe") {
			if (!selectedRecipe) return;
			submittedBulkVariantRef.current = "Recipe";
			issueCommands({
				data: {
					devices: Array.from(selectedDeviceIds),
					commands: selectedRecipe.commands,
				},
			});
			return;
		}

		submittedBulkVariantRef.current = bulkCommand.variant;
		issueCommands({
			data: {
				devices: Array.from(selectedDeviceIds),
				commands: [
					{
						id: -1,
						command: buildCommand(bulkCommand),
						continue_on_error: bulkCommand.continue_on_error,
					},
				],
			},
		});
	};

	// Focus search on '/' keypress
	useEffect(() => {
		function handleKeyDown(e: KeyboardEvent) {
			if (e.key !== "/") return;
			if (e.ctrlKey || e.metaKey || e.altKey) return;
			const target = e.target as HTMLElement;
			if (
				target.tagName === "INPUT" ||
				target.tagName === "TEXTAREA" ||
				target.tagName === "SELECT" ||
				target.isContentEditable
			)
				return;
			e.preventDefault();
			searchInputRef.current?.focus();
		}
		document.addEventListener("keydown", handleKeyDown);
		return () => document.removeEventListener("keydown", handleKeyDown);
	}, []);

	// Debounce search term
	// A ref, not just `isSearching` state: the URL-sync effect below reads this
	// without depending on it, so it doesn't rerun the instant the debounce
	// settles and race the URL update, wiping the just-typed term.
	const isSearchDebouncePendingRef = useRef(false);
	useEffect(() => {
		if (!searchTerm) {
			isSearchDebouncePendingRef.current = false;
			setDebouncedSearchTerm("");
			setIsSearching(false);
			return;
		}
		isSearchDebouncePendingRef.current = true;
		setIsSearching(true);
		const timer = setTimeout(() => {
			isSearchDebouncePendingRef.current = false;
			setDebouncedSearchTerm(searchTerm);
			setIsSearching(false);
		}, 300);

		return () => clearTimeout(timer);
	}, [searchTerm]);

	// Sync URL parameters with component state
	useEffect(() => {
		const searchParam = searchParams.get("search");
		const outdated = searchParams.get("outdated");
		const online = searchParams.get("online");
		const labelsParam = searchParams.get("labels");
		const releaseIdParam = searchParams.get("release_id");
		const distributionIdParam = searchParams.get("distribution_id");
		const approvedParam = searchParams.get("approved");
		const sortParam = searchParams.get("sort");
		const orderParam = searchParams.get("order");

		// Bypass the debounce so the URL's term is in the first query, not 300ms later.
		// Always assign (not just when present) so navigating to a URL without `search`
		// (e.g. the sidebar's plain /devices link) clears a stale term. Skipped while a
		// debounce is pending — see isSearchDebouncePendingRef above.
		if (!isSearchDebouncePendingRef.current) {
			setSearchTerm(searchParam ?? "");
			setDebouncedSearchTerm(searchParam ?? "");
		}

		if (outdated === "true") {
			setShowOutdatedOnly(true);
		}

		if (approvedParam === "false") {
			setShowPendingApproval(true);
		}

		const serviceDownParam = searchParams.get("service_not_running");
		if (serviceDownParam === "true") {
			setShowServiceDown(true);
		}

		if (online) {
			setOnlineStatusFilter(online as "all" | "online" | "offline");
		}

		if (labelsParam) {
			const parsedLabels = labelsParam.split(",");
			setLabelFilters(parsedLabels);
		}

		if (releaseIdParam) {
			const parsedReleaseId = parseInt(releaseIdParam, 10);
			if (!Number.isNaN(parsedReleaseId)) {
				setReleaseFilter(parsedReleaseId);
			}
		}

		if (distributionIdParam) {
			const parsedDistributionId = parseInt(distributionIdParam, 10);
			if (!Number.isNaN(parsedDistributionId)) {
				setDistributionFilter(parsedDistributionId);
			}
		}

		if (
			sortParam === GetDevicesSort.serial_number ||
			sortParam === GetDevicesSort.labels
		) {
			setSortField(sortParam);
		}

		if (orderParam === GetDevicesOrder.desc) {
			setSortDirection(GetDevicesOrder.desc);
		}
	}, [searchParams]);

	// Update URL when filters change
	const updateURL = (params: Record<string, string | undefined>) => {
		const current = new URLSearchParams(Array.from(searchParams.entries()));

		Object.entries(params).forEach(([key, value]) => {
			if (value == null || value === "") {
				current.delete(key);
			} else {
				current.set(key, value);
			}
		});

		const search = current.toString();
		const query = search ? `?${search}` : "";
		navigate(`/devices${query}`, { replace: true });
	};

	// Keep the term in the URL so it survives a back navigation from a device's detail page.
	// A comma/whitespace-only value (e.g. ",") parses to zero terms on the API side, so
	// treat it the same as empty rather than leaving a no-op `search=,` in the URL.
	// biome-ignore lint/correctness/useExhaustiveDependencies: updateURL reads searchParams via closure; including it would re-run this on every unrelated filter change, not just the search term.
	useEffect(() => {
		const hasTerm = debouncedSearchTerm
			.split(",")
			.some((term) => term.trim().length > 0);
		updateURL({ search: hasTerm ? debouncedSearchTerm : undefined });
	}, [debouncedSearchTerm]);

	const getDeviceStatus = (device: Device) => {
		if (!device.last_seen) return "offline";

		const lastSeen = new Date(device.last_seen);
		const now = new Date();
		const diffMinutes = (now.getTime() - lastSeen.getTime()) / (1000 * 60);

		return diffMinutes <= 3 ? "online" : "offline";
	};

	const getDeviceName = (device: Device) => device.serial_number;

	const getReleaseInfo = (device: Device) => {
		if (device.release) {
			return {
				distribution: device.release.distribution_name,
				version: device.release.version,
			};
		}
		return null;
	};

	const getIpLocationInfo = (device: Device) => {
		return device.ip_address || null;
	};

	const getFlagUrl = (countryCode: string) => {
		return `https://flagicons.lipis.dev/flags/4x3/${countryCode.toLowerCase()}.svg`;
	};

	const getStatusTooltip = (device: Device) => {
		const status = getDeviceStatus(device);
		const networkScore = device.network?.network_score;
		const downloadSpeed = device.network?.download_speed_mbps;
		const uploadSpeed = device.network?.upload_speed_mbps;
		const lastSeenText = device.last_seen
			? `${formatTimeAgo(new Date(device.last_seen))} ago`
			: "Never";

		if (status === "offline") {
			return `Offline\nLast seen: ${lastSeenText}`;
		}

		if (!networkScore) {
			return `Online\nLast seen: ${lastSeenText}`;
		}

		const qualityText =
			networkScore >= 4 ? "Excellent" : networkScore === 3 ? "Good" : "Poor";
		const downloadText = downloadSpeed
			? `↓ ${downloadSpeed.toFixed(1)} Mbps`
			: "";
		const uploadText = uploadSpeed ? `↑ ${uploadSpeed.toFixed(1)} Mbps` : "";
		const speedText =
			downloadText || uploadText
				? ` (${[downloadText, uploadText].filter(Boolean).join(" / ")})`
				: "";
		const lastTested = device.network?.updated_at
			? `${formatTimeAgo(new Date(device.network.updated_at))} ago`
			: "never";

		return `Online - ${qualityText} Network (${networkScore}/5)${speedText}\nLast tested: ${lastTested}\nLast seen: ${lastSeenText}`;
	};

	// A device waiting for its staggered bucket is scheduled, not outdated.
	const hasUpdatePending = (device: Device) => {
		return (
			device.release_id &&
			device.target_release_id &&
			device.release_id !== device.target_release_id &&
			!(
				device.target_release_eligible_at &&
				new Date(device.target_release_eligible_at).getTime() > Date.now()
			)
		);
	};

	const handleOutdatedToggle = () => {
		const newValue = !showOutdatedOnly;
		setShowOutdatedOnly(newValue);
		updateURL({ outdated: newValue ? "true" : undefined });
	};

	const handlePendingApprovalToggle = () => {
		const newValue = !showPendingApproval;
		setShowPendingApproval(newValue);
		setSelectedDeviceIds(new Set());
		updateURL({ approved: newValue ? "false" : undefined });
	};

	const handleServiceDownToggle = () => {
		const newValue = !showServiceDown;
		setShowServiceDown(newValue);
		updateURL({ service_not_running: newValue ? "true" : undefined });
	};

	const handleSort = (field: GetDevicesSort) => {
		if (sortField !== field) {
			setSortField(field);
			setSortDirection(GetDevicesOrder.asc);
			updateURL({ sort: field, order: GetDevicesOrder.asc });
			return;
		}

		if (sortDirection === GetDevicesOrder.asc) {
			setSortDirection(GetDevicesOrder.desc);
			updateURL({ sort: field, order: GetDevicesOrder.desc });
			return;
		}

		setSortField(null);
		setSortDirection(GetDevicesOrder.asc);
		updateURL({ sort: undefined, order: undefined });
	};

	const handleApproveAndAssign = async () => {
		if (!selectedApprovalRelease) return;

		const deviceIds = Array.from(selectedDeviceIds);
		const count = deviceIds.length;

		setApproveModalDevice(null);

		try {
			for (const deviceId of deviceIds) {
				await approveDeviceHook.mutateAsync({
					deviceId,
					data: { target_release_id: selectedApprovalRelease.id },
				});
			}

			queryClient.invalidateQueries({ queryKey: devicesQueryKey });
			setToast({
				message: `${count} device${count > 1 ? "s" : ""} approved → ${selectedDistribution} ${selectedApprovalRelease.version}`,
				type: "success",
			});
			setSelectedDeviceIds(new Set());
		} catch {
			setToast({
				message: `Failed to approve some devices`,
				type: "error",
			});
		} finally {
			setSelectedDistribution(null);
		}
	};

	const addLabelFilter = (labelInput: string) => {
		const parts = labelInput.split("=");
		if (parts.length === 2) {
			const [key, value] = parts;
			const newFilters = [...labelFilters, `${key.trim()}=${value.trim()}`];
			setLabelFilters(newFilters);

			// Update URL
			const labelsString = newFilters.join(",");
			updateURL({ labels: labelsString });
		}
	};

	const removeLabelFilter = (labelFilter: string) => {
		const newFilters = structuredClone(labelFilters).filter(
			(currentLabelFilter) => currentLabelFilter !== labelFilter,
		);
		setLabelFilters(newFilters);

		// Update URL
		const labelsString =
			newFilters.length > 0 ? newFilters.join(",") : undefined;
		updateURL({ labels: labelsString });
	};

	const handleOnlineStatusChange = (status: "all" | "online" | "offline") => {
		setOnlineStatusFilter(status);
		updateURL({ online: status === "all" ? undefined : status });
	};

	const handleReleaseFilterChange = (releaseId: number | undefined) => {
		setReleaseFilter(releaseId);
		setDistributionFilter(undefined); // Clear distribution filter when selecting a release
		setShowReleaseDropdown(false);
		setReleaseSearchQuery("");
		updateURL({
			release_id: releaseId?.toString(),
			distribution_id: undefined,
		});
	};

	const handleDistributionFilterChange = (
		distributionId: number | undefined,
	) => {
		setDistributionFilter(distributionId);
		setReleaseFilter(undefined); // Clear release filter when selecting a distribution
		setShowReleaseDropdown(false);
		setReleaseSearchQuery("");
		updateURL({
			distribution_id: distributionId?.toString(),
			release_id: undefined,
		});
	};

	// Close dropdown when clicking outside
	useEffect(() => {
		const handleClickOutside = (event: MouseEvent) => {
			if (
				releaseDropdownRef.current &&
				!releaseDropdownRef.current.contains(event.target as Node)
			) {
				setShowReleaseDropdown(false);
				setReleaseSearchQuery("");
			}
		};

		if (showReleaseDropdown) {
			document.addEventListener("mousedown", handleClickOutside);
		}

		return () => {
			document.removeEventListener("mousedown", handleClickOutside);
		};
	}, [showReleaseDropdown]);

	const formatTimeAgo = (date: Date) => {
		const now = new Date();
		const diff = now.getTime() - date.getTime();
		const minutes = Math.floor(diff / 60000);
		const hours = Math.floor(minutes / 60);
		const days = Math.floor(hours / 24);

		if (days > 0) return `${days}d`;
		if (hours > 0) return `${hours}h`;
		return `${minutes}m`;
	};

	return (
		<div className="flex flex-col flex-1 min-h-0 overflow-y-auto">
			{/* Toast Notification */}
			<Toast toast={toast} onClose={() => setToast(null)} />

			{/* Search and Filters */}
			<div className="px-4 sm:px-6 lg:px-8 pt-6 pb-3 shrink-0">
				<div className="flex flex-col space-y-3">
					<div className="flex flex-col sm:flex-row sm:items-center sm:justify-between gap-3">
						<div className="flex flex-wrap items-center gap-3">
							<div className="relative">
								<Search className="absolute left-3 top-1/2 transform -translate-y-1/2 text-gray-400 w-4 h-4" />
								<input
									ref={searchInputRef}
									type="text"
									placeholder="Search devices... (comma-separated)"
									value={searchTerm}
									onChange={(e) => setSearchTerm(e.target.value)}
									className="pl-10 pr-10 py-2 border border-gray-300 rounded-lg focus:ring-2 focus:ring-blue-500 focus:border-blue-500 text-sm text-gray-900 placeholder-gray-400"
								/>
								{isSearching ? (
									<Loader2 className="absolute right-3 top-1/2 transform -translate-y-1/2 text-gray-400 w-4 h-4 animate-spin" />
								) : (
									!searchTerm && (
										<kbd className="absolute right-3 top-1/2 -translate-y-1/2 text-gray-400 text-xs border border-gray-300 rounded px-1 py-0.5 font-mono leading-none pointer-events-none">
											/
										</kbd>
									)
								)}
							</div>

							{/* Online Status Filter */}
							<div className="flex gap-1.5">
								<Button
									variant={onlineStatusFilter === "all" ? "solid" : "soft"}
									tone={onlineStatusFilter === "all" ? "blue" : "gray"}
									onClick={() => handleOnlineStatusChange("all")}
								>
									All
								</Button>
								<Button
									variant={onlineStatusFilter === "online" ? "solid" : "soft"}
									tone={onlineStatusFilter === "online" ? "green" : "gray"}
									onClick={() => handleOnlineStatusChange("online")}
								>
									Online
								</Button>
								<Button
									variant={onlineStatusFilter === "offline" ? "solid" : "soft"}
									tone="gray"
									onClick={() => handleOnlineStatusChange("offline")}
								>
									Offline
								</Button>
							</div>

							{/* Outdated Filter */}
							<Button
								variant={showOutdatedOnly ? "solid" : "soft"}
								tone={showOutdatedOnly ? "orange" : "gray"}
								onClick={handleOutdatedToggle}
							>
								Outdated
							</Button>

							{/* Pending Approval Filter */}
							<Button
								variant={showPendingApproval ? "solid" : "soft"}
								tone={showPendingApproval ? "orange" : "gray"}
								onClick={handlePendingApprovalToggle}
							>
								Pending Approval
							</Button>

							{/* Service Not Running Filter */}
							<Button
								variant={showServiceDown ? "solid" : "soft"}
								tone={showServiceDown ? "orange" : "gray"}
								onClick={handleServiceDownToggle}
							>
								Service Down
							</Button>

							{/* Release Filter Dropdown */}
							<div className="relative" ref={releaseDropdownRef}>
								<button
									onClick={() => setShowReleaseDropdown(!showReleaseDropdown)}
									className={`flex items-center space-x-2 px-3 py-2 text-sm font-medium rounded-lg shadow-sm transition-all cursor-pointer ${
										releaseFilter != null || distributionFilter != null
											? "bg-purple-600 text-white hover:bg-purple-700"
											: "bg-gray-50 text-gray-700 border border-gray-200 hover:bg-gray-100"
									}`}
								>
									<GitBranch className="w-4 h-4" />
									<span>
										{selectedRelease
											? `${selectedRelease.distribution_name} ${selectedRelease.version}`
											: selectedDistributionName
												? `${selectedDistributionName} (all)`
												: "Release"}
									</span>
									<ChevronDown
										className={`w-4 h-4 transition-transform ${showReleaseDropdown ? "rotate-180" : ""}`}
									/>
								</button>

								{showReleaseDropdown && (
									<div className="absolute top-full left-0 mt-1 w-72 bg-white border border-gray-200/80 rounded-lg shadow-lg z-50">
										{/* Search input */}
										<div className="p-2 border-b border-gray-200">
											<div className="relative">
												<Search className="absolute left-2.5 top-1/2 transform -translate-y-1/2 w-4 h-4 text-gray-400" />
												<input
													type="text"
													placeholder="Search releases..."
													value={releaseSearchQuery}
													onChange={(e) =>
														setReleaseSearchQuery(e.target.value)
													}
													className="w-full pl-8 pr-3 py-1.5 text-sm border border-gray-200 rounded focus:ring-1 focus:ring-purple-500 focus:border-purple-500 text-gray-900 placeholder-gray-400"
													onClick={(e) => e.stopPropagation()}
												/>
											</div>
										</div>

										<div className="max-h-64 overflow-y-auto">
											{(releaseFilter != null ||
												distributionFilter != null) && (
												<button
													onClick={() => {
														setReleaseFilter(undefined);
														setDistributionFilter(undefined);
														setShowReleaseDropdown(false);
														setReleaseSearchQuery("");
														updateURL({
															release_id: undefined,
															distribution_id: undefined,
														});
													}}
													className="w-full px-3 py-2 text-left text-sm text-gray-700 hover:bg-gray-50 border-b border-gray-200 flex items-center space-x-2 cursor-pointer"
												>
													<X className="w-4 h-4 text-gray-400" />
													<span>Clear filter</span>
												</button>
											)}
											{sortedDistributions.length === 0 ? (
												<div className="px-3 py-4 text-sm text-gray-500 text-center">
													No releases available
												</div>
											) : (
												sortedDistributions.map((dist) => {
													const filteredReleases = dist.releases.filter(
														(release) =>
															releaseSearchQuery === "" ||
															release.version
																.toLowerCase()
																.includes(releaseSearchQuery.toLowerCase()) ||
															dist.name
																.toLowerCase()
																.includes(releaseSearchQuery.toLowerCase()),
													);

													const distMatchesSearch =
														releaseSearchQuery === "" ||
														dist.name
															.toLowerCase()
															.includes(releaseSearchQuery.toLowerCase());

													if (
														filteredReleases.length === 0 &&
														!distMatchesSearch
													)
														return null;

													const isExpanded =
														expandedDistributions.has(dist.id) ||
														releaseSearchQuery !== "";

													return (
														<div key={dist.name}>
															<div className="flex items-center">
																<button
																	onClick={(e) => {
																		e.stopPropagation();
																		setExpandedDistributions((prev) => {
																			const next = new Set(prev);
																			if (next.has(dist.id)) {
																				next.delete(dist.id);
																			} else {
																				next.add(dist.id);
																			}
																			return next;
																		});
																	}}
																	className="px-2 py-2 text-gray-400 hover:text-gray-600 cursor-pointer"
																>
																	<ChevronDown
																		className={`w-4 h-4 transition-transform ${isExpanded ? "rotate-0" : "-rotate-90"}`}
																	/>
																</button>
																<button
																	onClick={() =>
																		handleDistributionFilterChange(dist.id)
																	}
																	className={`flex-1 px-2 py-2 text-left text-sm font-medium flex items-center justify-between cursor-pointer transition-colors ${
																		distributionFilter === dist.id
																			? "bg-purple-50 text-purple-700"
																			: "text-gray-700 hover:bg-gray-50"
																	}`}
																>
																	<span>{dist.name}</span>
																	<span className="text-xs text-gray-400">
																		{dist.releases.length} release
																		{dist.releases.length !== 1 ? "s" : ""}
																	</span>
																</button>
															</div>
															{isExpanded && (
																<div className="border-l-2 border-gray-100 ml-4">
																	{filteredReleases.map((release) => (
																		<button
																			key={release.id}
																			onClick={() =>
																				handleReleaseFilterChange(release.id)
																			}
																			className={`w-full px-3 py-2 text-left text-sm hover:bg-gray-50 flex items-center justify-between cursor-pointer ${
																				releaseFilter === release.id
																					? "bg-purple-50 text-purple-700"
																					: "text-gray-700"
																			}`}
																		>
																			<div className="flex items-center space-x-2">
																				<Tag className="w-3 h-3 text-gray-400" />
																				<span className="font-mono">
																					{release.version}
																				</span>
																			</div>
																			<div className="flex items-center space-x-2">
																				{release.draft && (
																					<span className="px-1.5 py-0.5 text-xs bg-yellow-100 text-yellow-700 rounded">
																						Draft
																					</span>
																				)}
																				{release.yanked && (
																					<span className="px-1.5 py-0.5 text-xs bg-red-100 text-red-700 rounded">
																						Yanked
																					</span>
																				)}
																			</div>
																		</button>
																	))}
																</div>
															)}
														</div>
													);
												})
											)}
										</div>
									</div>
								)}
							</div>

							{/* Label Filter Input */}
							<LabelAutocomplete
								onSelect={addLabelFilter}
								existingFilters={labelFilters}
							/>

							{/* Active Label Filters - inline */}
							{labelFilters.length > 0 &&
								labelFilters.map((filter) => {
									const eq = filter.indexOf("=");
									const name = eq === -1 ? filter : filter.slice(0, eq);
									const value = eq === -1 ? undefined : filter.slice(eq + 1);
									return (
										<LabelChip
											key={filter}
											name={name}
											value={value}
											active
											title={`Remove filter: ${filter}`}
											onRemove={() => removeLabelFilter(filter)}
										/>
									);
								})}
						</div>
					</div>
				</div>
			</div>

			{/* Blocked registrations never create a device, so say so where operators look for new ones. */}
			{showPendingApproval && registrationAccess?.allowed_ips && (
				<RegistrationAccessNotice
					access={registrationAccess}
					allowedIps={registrationAccess.allowed_ips}
				/>
			)}

			{/* On short viewports the page is the single scroll region, so the list must not trap scrolling. */}
			<div className="flex-1 px-4 sm:px-6 lg:px-8 pb-6 [@media(min-height:40rem)]:min-h-64 [@media(min-height:40rem)]:overflow-y-auto">
				<div className="pb-2 text-sm text-gray-500">
					{loading
						? "Loading devices…"
						: totalDeviceCount == null
							? `${filteredDevices.length} device${filteredDevices.length === 1 ? "" : "s"}`
							: `${totalDeviceCount} device${totalDeviceCount === 1 ? "" : "s"}`}
				</div>
				<div className="border border-gray-200/80 rounded-xl overflow-hidden bg-white shadow-sm">
					<div className="sticky top-0 z-10 bg-gray-50 px-4 py-3 border-b border-gray-200">
						<div className="grid grid-cols-[auto_2fr_2fr_2fr_1fr_1fr] gap-4 text-xs font-medium text-gray-500 uppercase tracking-wide items-center">
							<div className="w-6 flex items-center justify-center">
								<button
									onClick={() => {
										if (
											selectedDeviceIds.size > 0 &&
											selectedDeviceIds.size === filteredDevices.length
										) {
											setSelectedDeviceIds(new Set());
										} else {
											setSelectedDeviceIds(
												new Set(filteredDevices.map((d) => d.id)),
											);
										}
									}}
									className={`w-5 h-5 rounded-full flex items-center justify-center transition-colors cursor-pointer ${
										selectedDeviceIds.size > 0 &&
										selectedDeviceIds.size === filteredDevices.length
											? "bg-blue-600"
											: selectedDeviceIds.size > 0
												? "bg-blue-400"
												: "border-2 border-gray-300 hover:border-gray-400"
									}`}
								>
									{selectedDeviceIds.size > 0 && (
										<svg
											className="w-3 h-3 text-white"
											fill="none"
											viewBox="0 0 24 24"
											stroke="currentColor"
										>
											<path
												strokeLinecap="round"
												strokeLinejoin="round"
												strokeWidth={2}
												d={
													selectedDeviceIds.size === filteredDevices.length
														? "M5 13l4 4L19 7"
														: "M20 12H4"
												}
											/>
										</svg>
									)}
								</button>
							</div>
							<SortableHeader
								label="Device"
								field={GetDevicesSort.serial_number}
								activeField={sortField}
								direction={sortDirection}
								onSort={handleSort}
							/>
							<SortableHeader
								label="Labels"
								field={GetDevicesSort.labels}
								activeField={sortField}
								direction={sortDirection}
								onSort={handleSort}
							/>
							<div>Location</div>
							<div className="flex items-center gap-2">
								<label htmlFor="reachability-range">Reachability</label>
								<Select
									id="reachability-range"
									value={reachabilityRange}
									onChange={(v) => setReachabilityRange(v as UptimeRange)}
									className="w-auto px-1.5 py-0.5 text-[11px] normal-case tracking-normal"
								>
									{UPTIME_RANGES.map((r) => (
										<option key={r.label} value={r.label}>
											{r.label}
										</option>
									))}
								</Select>
							</div>
							<div>Release</div>
						</div>
					</div>

					{loading ? (
						<LoadingSkeleton />
					) : (
						<div className="divide-y divide-gray-200">
							{filteredDevices.map((device) => (
								<div
									key={device.id}
									className="relative block px-4 py-3 hover:bg-gray-50 cursor-pointer transition-colors"
								>
									{/* z-0 doesn't reliably beat z-index:auto siblings; interactive row content needs z-10+ to stay above this. */}
									<Link
										to={`/devices/${device.serial_number}`}
										state={{ back: location.pathname + location.search }}
										className="absolute inset-0 z-[1]"
										aria-label={`Open device ${device.serial_number}`}
									/>
									<div className="grid grid-cols-[auto_2fr_2fr_2fr_1fr_1fr] gap-4 items-center">
										<div className="relative z-10 w-6 flex items-center justify-center">
											<button
												onClick={(e) => {
													e.stopPropagation();
													const newSet = new Set(selectedDeviceIds);
													if (selectedDeviceIds.has(device.id)) {
														newSet.delete(device.id);
													} else {
														newSet.add(device.id);
													}
													setSelectedDeviceIds(newSet);
												}}
												className={`w-5 h-5 rounded-full flex items-center justify-center transition-colors cursor-pointer ${
													selectedDeviceIds.has(device.id)
														? "bg-blue-600"
														: "border-2 border-gray-300 hover:border-gray-400"
												}`}
											>
												{selectedDeviceIds.has(device.id) && (
													<svg
														className="w-3 h-3 text-white"
														fill="none"
														viewBox="0 0 24 24"
														stroke="currentColor"
													>
														<path
															strokeLinecap="round"
															strokeLinejoin="round"
															strokeWidth={2}
															d="M5 13l4 4L19 7"
														/>
													</svg>
												)}
											</button>
										</div>
										<div>
											<div className="flex items-center space-x-3">
												<Cpu className="w-4 h-4 text-gray-400 flex-shrink-0" />
												<div className="min-w-0 flex-1">
													<div className="flex items-center space-x-2">
														<Tooltip
															content={getStatusTooltip(device)}
															className="z-10"
														>
															<Link
																to={`/devices/${device.serial_number}`}
																state={{
																	back: location.pathname + location.search,
																}}
																className="flex-shrink-0 cursor-help"
															>
																<NetworkQualityIndicator
																	isOnline={
																		getDeviceStatus(device) === "online"
																	}
																	networkScore={device.network?.network_score}
																/>
															</Link>
														</Tooltip>
														<div className="flex items-center space-x-2 min-w-0 flex-1">
															<div className="text-sm font-medium text-gray-900 truncate">
																{getDeviceName(device)}
															</div>
															<DevicePinBadge device={device} />
															{hasUpdatePending(device) && (
																<Tooltip
																	content={`Update pending: Release ${device.release_id} → ${device.target_release_id}`}
																	className="z-10"
																>
																	<Link
																		to={`/devices/${device.serial_number}`}
																		state={{
																			back: location.pathname + location.search,
																		}}
																		className="px-1.5 py-0.5 text-xs font-medium bg-orange-100 text-orange-800 rounded-full cursor-help flex-shrink-0 inline-block"
																	>
																		Outdated
																	</Link>
																</Tooltip>
															)}
														</div>
													</div>
												</div>
											</div>
										</div>

										<div className="relative z-10">
											{device.labels &&
											Object.keys(device.labels).length > 0 ? (
												<div className="flex flex-wrap gap-1.5">
													{Object.entries(device.labels).map(([key, value]) => {
														const filter = `${key}=${value}`;
														const isFiltered = labelFilters.includes(filter);
														return (
															<LabelChip
																key={key}
																name={key}
																value={value}
																active={isFiltered}
																title={
																	isFiltered
																		? `Remove filter: ${filter}`
																		: `Filter by ${filter}`
																}
																onClick={(e) => {
																	e.stopPropagation();
																	if (isFiltered) {
																		removeLabelFilter(filter);
																	} else {
																		const newFilters = [
																			...labelFilters,
																			filter,
																		];
																		setLabelFilters(newFilters);
																		const labelsString = newFilters.join(",");
																		updateURL({ labels: labelsString });
																	}
																}}
															/>
														);
													})}
												</div>
											) : (
												<span className="text-xs text-gray-400">-</span>
											)}
										</div>

										<div>
											{(() => {
												const ipInfo = getIpLocationInfo(device);
												if (!ipInfo) {
													return (
														<div className="text-sm text-gray-400">
															No location data
														</div>
													);
												}

												const locationParts = [];
												if (ipInfo.name) locationParts.push(ipInfo.name);
												if (ipInfo.city) locationParts.push(ipInfo.city);
												if (ipInfo.country) locationParts.push(ipInfo.country);

												return (
													<div className="flex items-center space-x-2">
														{ipInfo.country_code && (
															<img
																src={getFlagUrl(ipInfo.country_code)}
																alt={ipInfo.country || "Country flag"}
																className="w-4 h-3 flex-shrink-0 rounded-sm"
																onError={(e) => {
																	(e.target as HTMLImageElement).style.display =
																		"none";
																}}
															/>
														)}
														<div className="text-sm text-gray-600 truncate">
															{locationParts.join(", ") || "Unknown location"}
														</div>
													</div>
												);
											})()}
										</div>

										<ReachabilityCell
											serial={device.serial_number}
											range={reachabilityRange}
										/>

										<div>
											{getReleaseInfo(device) ? (
												<div className="flex flex-col space-y-1">
													<div className="flex items-center space-x-1">
														<GitBranch className="w-3 h-3 text-gray-400" />
														<span className="text-xs font-mono text-gray-600">
															{getReleaseInfo(device)!.distribution}
														</span>
													</div>
													<div className="flex items-center space-x-1">
														<Tag className="w-3 h-3 text-gray-400" />
														<span className="text-xs font-mono text-gray-600">
															{getReleaseInfo(device)!.version}
														</span>
													</div>
												</div>
											) : (
												<div className="flex items-center space-x-1">
													<GitBranch className="w-3 h-3 text-gray-400" />
													<span className="text-xs text-gray-500">
														No Release
													</span>
												</div>
											)}
										</div>
									</div>
								</div>
							))}
							{/* Infinite scroll sentinel */}
							<div ref={sentinelRef} />
							{isFetchingNextPage && <LoadingSkeleton />}
						</div>
					)}
				</div>
			</div>

			{/* Bulk Action Bar */}
			{selectedDeviceIds.size > 0 && (
				<div className="sticky bottom-0 shrink-0 bg-white border-t border-gray-200 shadow-lg p-4 flex flex-wrap items-center justify-between gap-3 z-40">
					<span className="text-sm font-medium text-gray-700">
						{selectedDeviceIds.size} device
						{selectedDeviceIds.size > 1 ? "s" : ""} selected
					</span>
					<div className="flex flex-wrap gap-2">
						<Button
							variant="soft"
							tone="gray"
							onClick={() => setSelectedDeviceIds(new Set())}
						>
							Clear Selection
						</Button>
						{showPendingApproval ? (
							<>
								<Button
									variant="solid"
									tone="red"
									icon={<XCircle className="w-4 h-4" />}
									onClick={() => {
										const deviceIds = Array.from(selectedDeviceIds);
										const count = deviceIds.length;
										if (
											!confirm(
												`Are you sure you want to reject ${count} device${count > 1 ? "s" : ""}? This will archive them.`,
											)
										) {
											return;
										}
										Promise.allSettled(
											deviceIds.map((id) =>
												rejectDeviceHook.mutateAsync({ deviceId: id }),
											),
										).then((results) => {
											const failure = results.find(
												(result) => result.status === "rejected",
											);
											queryClient.invalidateQueries({
												queryKey: devicesQueryKey,
											});
											if (failure) {
												const status = isAxiosError(failure.reason)
													? failure.reason.response?.status
													: undefined;
												setToast({
													message:
														status === 403
															? "You don't have permission to reject devices"
															: status === 409
																? "Previously approved devices cannot be rejected"
																: "Failed to reject some devices",
													type: "error",
												});
												return;
											}
											setToast({
												message: `${count} device${count > 1 ? "s" : ""} rejected and archived`,
												type: "success",
											});
											setSelectedDeviceIds(new Set());
										});
									}}
								>
									Reject
								</Button>
								<Button
									variant="solid"
									tone="green"
									icon={<CheckCircle className="w-4 h-4" />}
									onClick={() => {
										setApproveModalDevice(
											filteredDevices.find((d) =>
												selectedDeviceIds.has(d.id),
											) || null,
										);
										setSelectedDistribution(null);
									}}
								>
									Approve & Assign
								</Button>
							</>
						) : (
							<>
								<Button
									variant="solid"
									tone="purple"
									icon={<Terminal className="w-4 h-4" />}
									onClick={() => setShowBulkCommandModal(true)}
								>
									Run Command
								</Button>
								<Button
									variant="soft"
									tone="gray"
									onClick={() => setShowBulkEditSettings(true)}
								>
									Edit settings
								</Button>
								<Button
									variant="soft"
									tone="gray"
									onClick={() => setShowBulkApplySettings(true)}
								>
									Apply settings
								</Button>
								<Button
									variant="solid"
									tone="orange"
									onClick={() => setShowBulkDeployModal(true)}
								>
									Deploy to Selected
								</Button>
							</>
						)}
					</div>
				</div>
			)}

			{/* Every selected id, not only loaded ones, so filtered-out selections are not dropped. */}
			<BulkEditSettingsModal
				open={showBulkEditSettings}
				onClose={() => setShowBulkEditSettings(false)}
				onSaved={(message) => {
					setShowBulkEditSettings(false);
					setToast({ message, type: "success" });
				}}
				deviceIds={[...selectedDeviceIds]}
				target={bulkEditTarget(selectedDevices, selectedDeviceIds.size)}
			/>
			<BulkApplySettingsModal
				open={showBulkApplySettings}
				onClose={() => setShowBulkApplySettings(false)}
				onQueued={(message) => {
					setShowBulkApplySettings(false);
					setSelectedDeviceIds(new Set());
					setToast({ message, type: "success" });
				}}
				deviceIds={[...selectedDeviceIds]}
			/>

			{/* Bulk Deploy Modal */}
			<Modal
				open={showBulkDeployModal}
				onClose={() => {
					setShowBulkDeployModal(false);
					setSelectedReleaseId(undefined);
					setBulkDeployReleaseSearch("");
				}}
				title="Deploy to Selected Devices"
				footer={
					<>
						<Button
							variant="soft"
							tone="gray"
							disabled={isDeploying}
							onClick={() => {
								setShowBulkDeployModal(false);
								setSelectedReleaseId(undefined);
								setBulkDeployReleaseSearch("");
							}}
						>
							Cancel
						</Button>
						{bulkDeployStaggered && (
							<Button
								variant="soft"
								tone="red"
								disabled={bulkDeployDisabled || isDeploying}
								onClick={() => setShowAllAtOnceConfirm(true)}
							>
								Deploy all at once
							</Button>
						)}
						<Button
							variant="solid"
							tone="orange"
							loading={deployingStaggered}
							disabled={bulkDeployDisabled}
							onClick={() => handleBulkDeploy(false)}
						>
							{deployingStaggered
								? "Deploying..."
								: bulkDeployStaggered
									? "Deploy staggered"
									: "Deploy"}
						</Button>
					</>
				}
			>
				{/* Warning Banner */}
				<div className="bg-amber-50 border border-amber-200 rounded-lg p-4 mb-4">
					<div className="flex gap-3">
						<AlertTriangle className="w-5 h-5 text-amber-600 flex-shrink-0 mt-0.5" />
						<div>
							<p className="text-amber-800 font-medium">
								Direct Deployment - Bypasses Canary
							</p>
							<p className="text-amber-700 text-sm mt-1">
								This will deploy directly to {selectedDeviceIds.size} device
								{selectedDeviceIds.size > 1 ? "s" : ""} without the standard
								canary rollout process. Use with caution.
							</p>
						</div>
					</div>
				</div>

				{staggerPolicy && (
					<div className="bg-blue-50 border border-blue-200 rounded-lg p-4 mb-4">
						<p className="text-blue-800 font-medium">
							{bulkDeployStaggered
								? `Staggered over ${staggerPolicy.window_minutes} minutes`
								: "Deployed all at once"}
						</p>
						<p className="text-blue-700 text-sm mt-1">
							Selections of more than {staggerPolicy.bulk_threshold} devices are
							moved in groups opening {staggerPolicy.interval_minutes} minutes
							apart, so a site's devices don't all download at once.
							{bulkDeployStaggered
								? ` All ${selectedDeviceIds.size} devices will be allowed to update within ${staggerPolicy.window_minutes} minutes.`
								: ` These ${selectedDeviceIds.size} devices will update right away.`}
						</p>
					</div>
				)}

				{/* Distribution Mismatch Error */}
				{hasMixedDistributions && (
					<div className="bg-red-50 border border-red-200 rounded-lg p-4 mb-4">
						<p className="text-red-800 text-sm">
							Selected devices belong to different distributions. Please select
							devices from a single distribution.
						</p>
					</div>
				)}

				{/* No Distribution Warning */}
				{!hasMixedDistributions && distributionIds.size === 0 && (
					<div className="bg-yellow-50 border border-yellow-200 rounded-lg p-4 mb-4">
						<p className="text-yellow-800 text-sm">
							Selected devices have no release assigned. Please select devices
							that have a release.
						</p>
					</div>
				)}

				{/* Release Selector */}
				<div>
					<label className="block text-sm font-medium text-gray-700 mb-2">
						Target Release
					</label>
					{hasMixedDistributions || distributionIds.size === 0 ? (
						<div className="text-center py-4 text-gray-500 text-sm border border-gray-200 rounded-md">
							{hasMixedDistributions
								? "Cannot select release for mixed distributions"
								: "No releases available"}
						</div>
					) : availableReleasesForBulkDeploy.length === 0 ? (
						<div className="text-center py-4 text-gray-500 text-sm border border-gray-200 rounded-md">
							No releases available for this distribution
						</div>
					) : (
						<div className="space-y-3">
							{/* Search Input */}
							<div className="relative">
								<Search className="absolute left-3 top-1/2 -translate-y-1/2 w-4 h-4 text-gray-400" />
								<input
									type="text"
									placeholder="Search releases..."
									value={bulkDeployReleaseSearch}
									onChange={(e) => setBulkDeployReleaseSearch(e.target.value)}
									className="w-full pl-10 pr-3 py-2 bg-white text-gray-900 border border-gray-300 rounded-md focus:ring-amber-500 focus:border-amber-500 placeholder:text-gray-400"
								/>
							</div>

							{/* Release List */}
							<div className="border border-gray-200 rounded-md max-h-[280px] overflow-y-auto">
								{(() => {
									const filteredReleases = availableReleasesForBulkDeploy
										.filter(
											(release: Release) =>
												bulkDeployReleaseSearch === "" ||
												release.version
													.toLowerCase()
													.includes(bulkDeployReleaseSearch.toLowerCase()) ||
												release.distribution_name
													?.toLowerCase()
													.includes(bulkDeployReleaseSearch.toLowerCase()),
										)
										.sort(
											(a: Release, b: Release) =>
												new Date(b.created_at).getTime() -
												new Date(a.created_at).getTime(),
										);

									if (filteredReleases.length === 0) {
										return (
											<div className="text-center py-4 text-gray-500 text-sm">
												No releases match your search
											</div>
										);
									}

									return filteredReleases.map((release: Release) => (
										<button
											key={release.id}
											onClick={() => setSelectedReleaseId(release.id)}
											className={`w-full text-left p-3 border-b border-gray-200 last:border-b-0 hover:bg-gray-50 transition-colors cursor-pointer ${
												selectedReleaseId === release.id
													? "bg-amber-50 hover:bg-amber-50"
													: ""
											}`}
										>
											<div className="flex items-start justify-between">
												<div className="flex-1 min-w-0">
													<div className="flex items-center space-x-2">
														<div className="p-1.5 bg-gray-100 text-gray-600 rounded">
															<Tag className="w-3 h-3" />
														</div>
														<span className="font-medium text-gray-900">
															{release.version}
														</span>
														{release.draft && (
															<span className="px-2 py-0.5 text-xs font-medium bg-yellow-100 text-yellow-800 rounded-full">
																Draft
															</span>
														)}
														{release.yanked && (
															<span className="px-2 py-0.5 text-xs font-medium bg-red-100 text-red-800 rounded-full">
																Yanked
															</span>
														)}
													</div>
													<div className="flex items-center space-x-3 mt-1.5 text-xs text-gray-500">
														<div className="flex items-center space-x-1">
															<Calendar className="w-3 h-3" />
															<RelativeTime date={release.created_at} />
														</div>
														<div className="flex items-center space-x-1">
															<User className="w-3 h-3" />
															<span>
																{release.user_email ||
																	(release.user_id
																		? `User #${release.user_id}`
																		: "Unknown")}
															</span>
														</div>
													</div>
												</div>
												{selectedReleaseId === release.id && (
													<div className="flex-shrink-0 ml-2">
														<div className="w-5 h-5 bg-amber-600 rounded-full flex items-center justify-center">
															<svg
																className="w-3 h-3 text-white"
																fill="none"
																viewBox="0 0 24 24"
																stroke="currentColor"
															>
																<path
																	strokeLinecap="round"
																	strokeLinejoin="round"
																	strokeWidth={2}
																	d="M5 13l4 4L19 7"
																/>
															</svg>
														</div>
													</div>
												)}
											</div>
										</button>
									));
								})()}
							</div>
						</div>
					)}
				</div>
			</Modal>

			<EmergencyConfirmModal
				open={showAllAtOnceConfirm}
				title="Deploy to all selected devices at once?"
				confirmLabel="Deploy all at once"
				loading={isDeploying && bulkDeployMode === "allAtOnce"}
				onCancel={() => setShowAllAtOnceConfirm(false)}
				onConfirm={() => handleBulkDeploy(true)}
			/>

			{/* Bulk Command Modal */}
			<Modal
				open={showBulkCommandModal}
				onClose={() => {
					setShowBulkCommandModal(false);
					// Escape/backdrop/X bypass the Cancel button's isIssuingCommands
					// guard: don't reset while a dispatch is in flight, or the
					// eventual onError lands its banner on an already-reset form.
					if (!isIssuingCommands) resetBulkCommandForm();
				}}
				title="Run Command on Selected Devices"
				footer={
					<>
						<Button
							variant="soft"
							tone="gray"
							disabled={isIssuingCommands}
							onClick={() => {
								setShowBulkCommandModal(false);
								resetBulkCommandForm();
							}}
						>
							Cancel
						</Button>
						<Button
							variant="solid"
							tone="purple"
							loading={isIssuingCommands}
							disabled={!isBulkCommandValid}
							onClick={handleBulkCommand}
						>
							{isIssuingCommands ? "Sending..." : "Run Command"}
						</Button>
					</>
				}
			>
				{/* Info Banner */}
				<div className="bg-purple-50 border border-purple-200 rounded-lg p-4 mb-4">
					<div className="flex gap-3">
						<Terminal className="w-5 h-5 text-purple-600 flex-shrink-0 mt-0.5" />
						<div>
							<p className="text-purple-800 font-medium">
								Execute Command on {selectedDeviceIds.size} Device
								{selectedDeviceIds.size > 1 ? "s" : ""}
							</p>
							<p className="text-purple-700 text-sm mt-1">
								The command will be queued and executed on all selected devices
								when they check in.
							</p>
						</div>
					</div>
				</div>

				{bulkCommandError && (
					<div className="bg-red-50 border border-red-200 text-red-700 text-sm rounded-lg p-3 mb-4">
						{bulkCommandError}
					</div>
				)}

				{/* Mode toggle */}
				<div className="flex items-center gap-1 mb-4 bg-gray-100 rounded-lg p-1 w-fit">
					{(["custom", "recipe"] as const).map((mode) => (
						<button
							key={mode}
							type="button"
							onClick={() => setBulkCommandMode(mode)}
							className={`px-3 py-1.5 text-sm font-medium rounded-md cursor-pointer transition-colors ${
								bulkCommandMode === mode
									? "bg-white text-gray-900 shadow-sm"
									: "text-gray-500 hover:text-gray-700"
							}`}
						>
							{mode === "custom" ? "Custom command" : "Recipe"}
						</button>
					))}
				</div>

				{bulkCommandMode === "custom" ? (
					<div>
						<label className="block text-sm font-medium text-gray-700 mb-2">
							Command
						</label>
						<CommandFields
							command={bulkCommand}
							options={BULK_COMMAND_OPTIONS}
							onChange={setBulkCommand}
							onSubmit={handleBulkCommand}
						/>
						<p className="mt-1 text-xs text-gray-500">
							Runs on all selected devices
						</p>
					</div>
				) : (
					<div>
						<label
							htmlFor="bulk-command-recipe"
							className="block text-sm font-medium text-gray-700 mb-2"
						>
							Recipe
						</label>
						{isLoadingRecipes ? (
							<p className="text-sm text-gray-500">Loading recipes…</p>
						) : isRecipesError ? (
							<p className="text-sm text-red-600">Failed to load recipes</p>
						) : recipes.length === 0 ? (
							<p className="text-sm text-gray-500">No recipes saved yet</p>
						) : (
							<Select
								id="bulk-command-recipe"
								value={selectedRecipeId != null ? String(selectedRecipeId) : ""}
								onChange={(value) =>
									setSelectedRecipeId(value ? Number(value) : null)
								}
								className="w-full"
							>
								<option value="">Select a recipe…</option>
								{recipes.map((recipe) => (
									<option key={recipe.id} value={recipe.id}>
										{recipe.name}
									</option>
								))}
							</Select>
						)}
						<p className="mt-1 text-xs text-gray-500">
							Runs the recipe's commands on all selected devices
						</p>
					</div>
				)}
			</Modal>

			{/* Approve & Assign Distribution Modal */}
			<Modal
				open={!!approveModalDevice}
				onClose={() => setApproveModalDevice(null)}
				title="Approve & Assign Distribution"
				subtitle={`${selectedDeviceIds.size} device${selectedDeviceIds.size > 1 ? "s" : ""}`}
				footer={
					<>
						<Button
							variant="soft"
							tone="gray"
							onClick={() => setApproveModalDevice(null)}
						>
							Cancel
						</Button>
						<Button
							variant="solid"
							tone="green"
							icon={<CheckCircle className="w-4 h-4" />}
							disabled={!selectedApprovalRelease}
							onClick={handleApproveAndAssign}
						>
							{selectedApprovalRelease
								? `Approve → ${selectedApprovalRelease.version}`
								: "Approve & Assign"}
						</Button>
					</>
				}
			>
				<label className="block text-sm font-medium text-gray-700 mb-3">
					Select a distribution
				</label>

				{Object.keys(approvalDistributionMap).length === 0 ? (
					<div className="text-center py-6 text-gray-500 text-sm border border-gray-200 rounded-md">
						No distributions with stable releases available
					</div>
				) : (
					<div className="space-y-2 max-h-64 overflow-y-auto">
						{Object.entries(approvalDistributionMap).map(
							([distName, { latestRelease, count }]) => (
								<button
									key={distName}
									onClick={() => setSelectedDistribution(distName)}
									className={`w-full text-left p-4 rounded-lg border transition-colors cursor-pointer ${
										selectedDistribution === distName
											? "border-blue-500 bg-blue-50"
											: "border-gray-200 hover:border-gray-300 hover:bg-gray-50"
									}`}
								>
									<div className="flex items-center justify-between">
										<div className="flex items-center space-x-3">
											<Layers
												className={`w-5 h-5 ${
													selectedDistribution === distName
														? "text-blue-600"
														: "text-gray-400"
												}`}
											/>
											<div>
												<p className="font-medium text-gray-900">{distName}</p>
												<p className="text-xs text-gray-500 mt-0.5">
													Latest: {latestRelease.version} ·{" "}
													<RelativeTime date={latestRelease.created_at} /> ·{" "}
													{count} release{count !== 1 ? "s" : ""}
												</p>
											</div>
										</div>
										{selectedDistribution === distName && (
											<div className="w-5 h-5 bg-blue-600 rounded-full flex items-center justify-center flex-shrink-0">
												<svg
													className="w-3 h-3 text-white"
													fill="none"
													viewBox="0 0 24 24"
													stroke="currentColor"
												>
													<path
														strokeLinecap="round"
														strokeLinejoin="round"
														strokeWidth={2}
														d="M5 13l4 4L19 7"
													/>
												</svg>
											</div>
										)}
									</div>
								</button>
							),
						)}
					</div>
				)}
			</Modal>
		</div>
	);
};

export default DevicesPage;

function RegistrationAccessNotice({
	access,
	allowedIps,
}: {
	access: RegistrationAccess;
	allowedIps: string[];
}) {
	const allowed =
		allowedIps.length > 0
			? `restricted to ${allowedIps.join(", ")}`
			: "blocked for all IPs";
	const yourIp = access.client_ip ?? "unknown";
	return (
		<div className="px-4 sm:px-6 lg:px-8 pb-3">
			{access.client_allowed ? (
				<p className="text-sm text-gray-500">
					Device registration is {allowed}. Your network ({yourIp}) is allowed;
					devices registering from other networks are rejected and won't appear
					here.
				</p>
			) : (
				<AlertBanner
					tone="amber"
					title="Devices on your network can't register"
				>
					Device registration is {allowed}. Your network ({yourIp}) isn't on the
					list, so devices registering from it are rejected and won't appear
					here.
				</AlertBanner>
			)}
		</div>
	);
}
