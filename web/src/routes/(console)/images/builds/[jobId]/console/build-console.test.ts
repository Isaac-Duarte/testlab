import { describe, expect, it } from 'vitest';
import type { Job } from '#lib/api/types/Job.js';
import { buildEndedState, buildStepSummary, isPostShutdownStep } from './build-console.js';

const WIN_STEPS = [
	'Writing the answer file',
	'Creating the build machine',
	'Starting the installer',
	'Installing Windows',
	'Installing drivers, guest agent, Remote Desktop and OpenSSH',
	'Generalizing Windows with sysprep',
	'Saving the golden image',
	'Removing the build machine'
];

function makeJob(overrides: Partial<Job> = {}): Job {
	return {
		id: 'job-1',
		kind: 'build_golden',
		state: 'running',
		machine_id: null,
		user_id: 'u-1',
		message: 'Installing Windows',
		progress: 0.45,
		eta_seconds: 600,
		step_index: 3,
		step_count: WIN_STEPS.length,
		step_label: 'Installing Windows',
		steps: WIN_STEPS,
		error: null,
		created_at: '2026-01-01T00:00:00Z',
		updated_at: '2026-01-01T00:05:00Z',
		...overrides
	};
}

describe('build-console helpers', () => {
	it('returns null while the build VM is booting or running installer steps', () => {
		expect(buildEndedState(makeJob({ step_index: 0, step_label: WIN_STEPS[0] }))).toBeNull();
		expect(buildEndedState(makeJob({ step_index: 3, step_label: WIN_STEPS[3] }))).toBeNull();
		expect(buildEndedState(makeJob({ step_index: 5, step_label: WIN_STEPS[5] }))).toBeNull();
		expect(isPostShutdownStep(makeJob({ step_index: 5, step_label: WIN_STEPS[5] }))).toBe(false);
	});

	it('detects post-shutdown saving and cleanup steps cleanly', () => {
		const saving = makeJob({ step_index: 6, step_label: 'Saving the golden image' });
		expect(isPostShutdownStep(saving)).toBe(true);
		expect(buildEndedState(saving)).toMatchObject({
			kind: 'saving',
			title: 'Saving the base image'
		});

		const removing = makeJob({ step_index: 7, step_label: 'Removing the build machine' });
		expect(isPostShutdownStep(removing)).toBe(true);
		expect(buildEndedState(removing)).toMatchObject({ kind: 'saving' });
	});

	it('maps succeeded, failed, and cancelled terminal states', () => {
		expect(buildEndedState(makeJob({ state: 'succeeded' }))).toMatchObject({
			kind: 'succeeded',
			title: 'Base image build finished'
		});
		expect(
			buildEndedState(
				makeJob({
					state: 'failed',
					error: { code: 'internal', message: 'ISO checksum mismatch', hint: null }
				})
			)
		).toMatchObject({
			kind: 'failed',
			title: 'Base image build failed',
			hint: 'ISO checksum mismatch'
		});
		expect(buildEndedState(makeJob({ state: 'cancelled' }))).toMatchObject({
			kind: 'cancelled',
			title: 'Base image build cancelled'
		});
	});

	it('formats live step summary with progress percentage', () => {
		expect(buildStepSummary(makeJob())).toBe('Step 4 of 8: Installing Windows · 45%');
		expect(buildStepSummary(makeJob({ state: 'succeeded', progress: 1 }))).toBe(
			'Step 4 of 8: Installing Windows'
		);
	});
});
