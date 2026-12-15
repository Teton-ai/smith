import { Button } from "@teton/smith-ui";
import { ArrowUpCircle } from "lucide-react";
import { useId, useState } from "react";
import { Link, useNavigate } from "react-router";
import {
	type Release,
	useGetDistributionReleases,
	usePromoteRelease,
} from "@/app/api-client";
import { Modal } from "@/app/components/modal";
import { requestErrorMessage } from "@/app/utils/release";

/** The stable version an RC is suggested to become: `1.5.0-rc.2` → `1.5.0`. */
export const stableVersionOf = (version: string) =>
	version.replace(/-rc.*$/, "");

/**
 * Creates a stable draft release from a release candidate. Shared by the
 * release page and the RC's deployment page so both promote the same way.
 */
export function PromoteReleaseModal({
	release,
	open,
	onClose,
}: {
	release: Release;
	open: boolean;
	onClose: () => void;
}) {
	const navigate = useNavigate();
	const versionId = useId();
	const [version, setVersion] = useState(() =>
		stableVersionOf(release.version),
	);
	const [error, setError] = useState<string | null>(null);

	const { data: releases = [] } = useGetDistributionReleases(
		release.distribution_id,
		undefined,
		{ query: { enabled: open } },
	);
	const trimmed = version.trim();
	// The API doesn't reject duplicate versions, so a second promotion would
	// create a second release with the same name.
	const existing = releases.find(
		(r) => r.id !== release.id && !r.yanked && r.version === trimmed,
	);

	const promote = usePromoteRelease({
		mutation: {
			onMutate: () => setError(null),
			onSuccess: (newReleaseId) => navigate(`/releases/${newReleaseId}`),
			onError: (err) => setError(requestErrorMessage(err)),
		},
	});

	return (
		<Modal
			open={open}
			onClose={onClose}
			title={`Promote v${release.version}`}
			subtitle="Create a stable release from this release candidate"
			footer={
				<>
					<Button variant="soft" tone="gray" onClick={onClose}>
						Cancel
					</Button>
					<Button
						variant="solid"
						tone="blue"
						loading={promote.isPending}
						disabled={!trimmed || !!existing}
						icon={<ArrowUpCircle className="w-4 h-4" />}
						onClick={() =>
							promote.mutate({
								releaseId: release.id,
								data: { version: trimmed },
							})
						}
					>
						Promote
					</Button>
				</>
			}
		>
			<div className="space-y-4 text-sm text-gray-700">
				<div>
					<label
						htmlFor={versionId}
						className="block text-xs font-medium text-gray-700 mb-1"
					>
						Stable version
					</label>
					<input
						id={versionId}
						type="text"
						value={version}
						onChange={(e) => setVersion(e.target.value)}
						className="w-full px-2.5 py-1.5 text-sm bg-white text-gray-900 border border-gray-300 rounded-md focus:ring-blue-500 focus:border-blue-500"
					/>
					{existing && (
						<p className="mt-1 text-xs text-red-700">
							v{existing.version} already exists.{" "}
							<Link
								to={`/releases/${existing.id}`}
								className="underline font-medium"
								onClick={onClose}
							>
								Open it
							</Link>
						</p>
					)}
				</div>
				<p>
					The new release gets the same packages and services, and starts as a
					draft. Devices running the release candidate aren't affected.
				</p>
				<p>
					Next, publish the draft and deploy it to roll it out to the fleet
					through canaries.
				</p>
				{error && <p className="text-red-700">{error}</p>}
			</div>
		</Modal>
	);
}
