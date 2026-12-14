// Image library actions (admins): call labd, follow the job, and say how it went.
import { goto } from '$app/navigation';
import { api } from '#lib/api/client.js';
import type { Image } from '#lib/api/types/Image.js';
import type { Job } from '#lib/api/types/Job.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import { refresh, trackAttemptedJob } from './actions.js';
import { jobs } from './jobs.svelte.js';
import { keys } from './query.js';
import { toasts } from './toasts.svelte.js';

function refreshLibrary() {
	void refresh(keys.images);
	void refresh(keys.catalog);
}

const watch = (id: string) => [
	{ label: 'Watch progress', run: () => void goto(`/images#setup-${id}`) }
];

export const downloadImage = (catalogId: string, name: string): Promise<Job | undefined> =>
	trackAttemptedJob(
		() => api.downloadImage({ catalog_id: catalogId }),
		{
			running: `Downloading ${name}`,
			runningActions: watch(catalogId),
			done: `${name} is downloaded`,
			doneBody: 'Checksum verified.',
			failed: `Couldn’t download ${name}`,
			retry: () => void downloadImage(catalogId, name)
		},
		{ onStarted: refreshLibrary }
	);

async function registerAndTrack(
	name: string,
	doneBody: string,
	call: () => Promise<Job>
): Promise<Job> {
	const job = await call();
	refreshLibrary();
	jobs.track(job, {
		running: `Checking ${name}`,
		done: `${name} is in the library`,
		doneBody,
		failed: `Couldn’t add ${name}`
	});
	return job;
}

export const registerImage = (catalogId: string, name: string, path: string): Promise<Job> =>
	registerAndTrack(name, 'Verified. It’s read in place on the host.', () =>
		api.registerImage({ catalog_id: catalogId, path: path.trim() })
	);

export const registerCustomIso = (opts: {
	name: string;
	os: OsFamily;
	description: string;
	path: string;
	required_node_labels?: string[];
}): Promise<Job> => {
	const name = opts.name.trim();
	const description = opts.description.trim();
	return registerAndTrack(name, 'Verified. Ready to boot in New machine.', () =>
		api.registerImage({
			path: opts.path.trim(),
			name,
			os: opts.os,
			...(description ? { description } : {}),
			...(opts.required_node_labels?.length
				? { required_node_labels: opts.required_node_labels }
				: {})
		})
	);
};

export const buildImage = (catalogId: string, name: string): Promise<Job | undefined> =>
	trackAttemptedJob(
		() => api.buildImage({ catalog_id: catalogId, keep_vm_on_failure: false }),
		{
			running: `Building the ${name} base image`,
			runningActions: watch(catalogId),
			done: `The ${name} base image is ready`,
			doneBody: `${name} machines can now be created.`,
			failed: `Couldn’t build the ${name} base image`,
			retry: () => void buildImage(catalogId, name)
		},
		{ onStarted: refreshLibrary }
	);

export async function deleteImage(img: Pick<Image, 'id' | 'name'>): Promise<void> {
	await api.deleteImage(img.id);
	refreshLibrary();
	toasts.success(`${img.name} was removed from the library`);
}

export async function updateImage(
	img: Pick<Image, 'id'>,
	name: string,
	description: string,
	os?: OsFamily,
	requiredNodeLabels?: string[]
): Promise<void> {
	await api.updateImage(img.id, {
		name,
		description,
		...(os ? { os } : {}),
		...(requiredNodeLabels !== undefined ? { required_node_labels: requiredNodeLabels } : {})
	});
	refreshLibrary();
	toasts.success('Saved');
}

export async function retryImage(
	failedImage: Image | undefined,
	again: () => Promise<unknown>
): Promise<void> {
	if (failedImage?.state === 'failed') {
		try {
			await api.deleteImage(failedImage.id);
		} catch {
			// Not fatal: a failed record doesn't block a new attempt.
		}
	}
	await again();
}
