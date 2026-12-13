// Image library actions (admins): call labd, follow the job, and say how it went.
import { goto } from '$app/navigation';
import { api } from '#lib/api/client.js';
import type { Image } from '#lib/api/types/Image.js';
import type { Job } from '#lib/api/types/Job.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import { attempt } from './actions.js';
import { jobs } from './jobs.svelte.js';
import { keys, queryClient } from './query.js';
import { toasts } from './toasts.svelte.js';

function refreshLibrary() {
	void queryClient.invalidateQueries({ queryKey: keys.images });
	void queryClient.invalidateQueries({ queryKey: keys.catalog });
}

const watch = (id: string) => [
	{ label: 'Watch progress', run: () => void goto(`/images#setup-${id}`) }
];

/** Download a catalog entry's file (an OS cloud image or a driver disc). */
export async function downloadImage(catalogId: string, name: string): Promise<Job | undefined> {
	const failed = `Couldn’t download ${name}`;
	const job = await attempt(
		() => api.downloadImage({ catalog_id: catalogId }),
		failed,
		() => void downloadImage(catalogId, name)
	);
	if (job) {
		refreshLibrary();
		jobs.track(job, {
			running: `Downloading ${name}`,
			runningActions: watch(catalogId),
			done: `${name} is downloaded`,
			doneBody: 'Checksum verified.',
			failed,
			retry: () => void downloadImage(catalogId, name)
		});
	}
	return job;
}

/** Use a file already on the host. Testlab checks it (SHA-256) and never moves or changes it. */
export async function registerImage(catalogId: string, name: string, path: string): Promise<Job> {
	// Errors go back to the dialog, which shows them next to the path.
	const job = await api.registerImage({ catalog_id: catalogId, path: path.trim() });
	refreshLibrary();
	jobs.track(job, {
		running: `Checking ${name}`,
		done: `${name} is in the library`,
		doneBody: 'Verified. It’s read in place on the host.',
		failed: `Couldn’t add ${name}`
	});
	return job;
}

/** Use a custom ISO file already on the controller. Verified in place; never moved or deleted. */
export async function registerCustomIso(opts: {
	name: string;
	os: OsFamily;
	description: string;
	path: string;
	required_node_labels?: string[];
}): Promise<Job> {
	const name = opts.name.trim();
	const description = opts.description.trim();
	const job = await api.registerImage({
		path: opts.path.trim(),
		name,
		os: opts.os,
		...(description ? { description } : {}),
		...(opts.required_node_labels && opts.required_node_labels.length > 0
			? { required_node_labels: opts.required_node_labels }
			: {})
	});
	refreshLibrary();
	jobs.track(job, {
		running: `Checking ${name}`,
		done: `${name} is in the library`,
		doneBody: 'Verified. Ready to boot in New machine.',
		failed: `Couldn’t add ${name}`
	});
	return job;
}

/** Build a golden image: an unattended install, about 15 minutes. */
export async function buildImage(catalogId: string, name: string): Promise<Job | undefined> {
	const failed = `Couldn’t build the ${name} base image`;
	const job = await attempt(
		() => api.buildImage({ catalog_id: catalogId, keep_vm_on_failure: false }),
		failed,
		() => void buildImage(catalogId, name)
	);
	if (job) {
		refreshLibrary();
		jobs.track(job, {
			running: `Building the ${name} base image`,
			runningActions: watch(catalogId),
			done: `The ${name} base image is ready`,
			doneBody: `${name} machines can now be created.`,
			failed,
			retry: () => void buildImage(catalogId, name)
		});
	}
	return job;
}

/** Delete an image. Throws so the dialog can show labd's refusal (e.g. machines still use it). */
export async function deleteImage(img: Pick<Image, 'id' | 'name'>): Promise<void> {
	await api.deleteImage(img.id);
	refreshLibrary();
	toasts.success(`${img.name} was removed from the library`);
}

/** Rename a custom base image or custom ISO, or update its description / OS family / node labels. */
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

/** Start over after a failure: forget the failed file, then try again. */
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
