// Pure helpers for the image-build live console: detecting post-shutdown saving/terminal states
// and formatting live step/progress summaries.
import type { Job } from '#lib/api/types/Job.js';
import { isActiveJob } from '#lib/domain/status.js';

export interface BuildEndedState {
	kind: 'saving' | 'succeeded' | 'failed' | 'cancelled';
	title: string;
	hint: string;
}

/** True once the build VM has shut down to flatten/save the image or clean up. */
export function isPostShutdownStep(j: Job): boolean {
	if (j.state !== 'running') return false;
	const label = j.step_label ?? '';
	if (/\bsaving\b|\bremoving\b/i.test(label)) return true;
	if (j.steps.length >= 4 && j.step_index !== null && j.step_index >= j.steps.length - 2) {
		return true;
	}
	return false;
}

/** Terminal or post-shutdown state for a `build_golden` job, or null while the build VM may run. */
export function buildEndedState(job: Job | undefined): BuildEndedState | null {
	if (!job || job.kind !== 'build_golden') return null;
	if (job.state === 'succeeded') {
		return {
			kind: 'succeeded',
			title: 'Base image build finished',
			hint: 'The temporary machine has shut down and the base image is ready on Images.'
		};
	}
	if (job.state === 'failed') {
		return {
			kind: 'failed',
			title: 'Base image build failed',
			hint: job.error?.message || job.message || 'Check the full build log for details.'
		};
	}
	if (job.state === 'cancelled') {
		return {
			kind: 'cancelled',
			title: 'Base image build cancelled',
			hint: 'The temporary machine was deleted.'
		};
	}
	if (isPostShutdownStep(job)) {
		return {
			kind: 'saving',
			title: 'Saving the base image',
			hint: 'The temporary machine has shut down. Finalizing the image continues in the background.'
		};
	}
	return null;
}

export function buildStepSummary(job: Job | undefined): string {
	if (!job || job.kind !== 'build_golden') return '';
	const total = job.steps.length || job.step_count || 0;
	const label = job.step_label || job.message;
	const parts: string[] = [];
	if (total > 0 && job.step_index !== null) {
		const idx = Math.min(job.step_index + 1, total);
		parts.push(label ? `Step ${idx} of ${total}: ${label}` : `Step ${idx} of ${total}`);
	} else if (label) {
		parts.push(label);
	}
	if (job.progress !== null && job.progress !== undefined && isActiveJob(job)) {
		parts.push(`${Math.round(job.progress * 100)}%`);
	}
	return parts.join(' · ');
}
