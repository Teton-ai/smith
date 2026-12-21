import { useQuery } from "@tanstack/react-query";
import { useClientMutator } from "@/app/api-client-mutator";

export interface DeviceServiceHealth {
	device_id: number;
	serial_number: string;
	release_service_id: number;
	service_name: string;
	active_state: string;
	n_restarts: number;
	checked_at: string;
}

/** Service health of one wave's devices; wave 0 (the canaries) by default. */
export const useDeploymentServiceHealth = (
	releaseId: number,
	wave = 0,
	enabled = true,
) => {
	const fetcher = useClientMutator<DeviceServiceHealth[]>();

	return useQuery({
		queryKey: ["deploymentServiceHealth", releaseId, wave],
		queryFn: () =>
			fetcher({
				url: `/releases/${releaseId}/deployment/service-health`,
				method: "GET",
				params: { wave },
			}),
		enabled: !!releaseId && enabled,
		refetchInterval: 5000,
	});
};
