import { describe, expect, it } from 'vitest';
import { job } from '#lib/test-fixtures.js';
import { createPlan, expectedSteps, planIndex, planSentence } from './create-plan.js';

const win = { kind: 'win' as const, name: 'Windows 11' };
const ubuntu = { kind: 'linux' as const, name: 'Ubuntu 24.04' };

describe('create plan', () => {
	it('mirrors labd’s steps before there is a job', () => {
		expect(expectedSteps(win, true)).toEqual([
			'Copying the image',
			'Starting the machine',
			'Waiting for Windows to finish setting up',
			'Taking the clean snapshot'
		]);
		expect(expectedSteps(ubuntu, true)[2]).toBe('Waiting for the first boot to finish');
		expect(expectedSteps(ubuntu, false)).toEqual([
			'Copying the image',
			'Starting the machine',
			'Waiting for the first boot to finish'
		]);
		expect(planSentence(createPlan(ubuntu, false))).toBe(
			'copies the Ubuntu 24.04 image, starts it, then waits for the first boot to finish'
		);
	});

	it('uses the job’s own steps, with our words where we know the label', () => {
		const p = createPlan(win, false, { steps: ['Copying the image', 'Something new'] });
		expect(p.map((s) => s.label)).toEqual(['Copying the image', 'Something new']);
		expect(p[0]?.help).toContain('Windows 11');
		expect(p[1]).toEqual({ label: 'Something new', help: '', does: 'something new' });
	});

	it('follows step_index, and is past the end once the job succeeded', () => {
		const steps = expectedSteps(win, true);
		expect(planIndex(undefined, 4)).toBe(0);
		expect(
			planIndex(job({ kind: 'create_machine', steps, step_index: null, state: 'queued' }), 4)
		).toBe(0);
		expect(planIndex(job({ kind: 'create_machine', steps, step_index: 2 }), 4)).toBe(2);
		expect(planIndex(job({ kind: 'create_machine', steps, step_index: 9 }), 4)).toBe(3);
		expect(
			planIndex(job({ kind: 'create_machine', steps, step_index: 3, state: 'succeeded' }), 4)
		).toBe(4);
	});
});
