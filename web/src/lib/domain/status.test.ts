import { describe, expect, it } from 'vitest';
import { job } from '#lib/test-fixtures.js';
import { activeJobsSummary, JOB_NAMES, jobTitle, machineStatus, waitingLabel } from './status.js';

describe('resize_machine status labels', () => {
	it('shows Resizing while active and Resize machine in activity lists', () => {
		const j = job({ kind: 'resize_machine', state: 'running' });
		expect(machineStatus('stopped', j).label).toBe('Resizing');
		expect(jobTitle(j, 'win11-dana')).toBe('Resizing win11-dana');
		expect(JOB_NAMES.resize_machine).toBe('Resize machine');
	});
});

describe('hibernated status and hibernate job labels', () => {
	it('renders Hibernated with a moon shape and Hibernating while the job runs', () => {
		expect(machineStatus('hibernated')).toEqual({
			tone: 'pause',
			shape: 'moon',
			label: 'Hibernated'
		});
		const j = job({ kind: 'hibernate', state: 'running' });
		expect(machineStatus('running', j).label).toBe('Hibernating');
		expect(jobTitle(j, 'win11-dana')).toBe('Hibernating win11-dana');
		expect(JOB_NAMES.hibernate).toBe('Hibernate');
	});
});

describe('clone status labels', () => {
	it('shows Cloning with progress while active and Clone machine in activity lists', () => {
		const j = job({ kind: 'clone', state: 'running', progress: 0.45 });
		expect(machineStatus('creating', j).label).toBe('Cloning 45%');
		expect(jobTitle(j, 'win11-fork')).toBe('Cloning win11-fork');
		expect(JOB_NAMES.clone).toBe('Clone machine');
	});
});

describe('activeJobsSummary', () => {
	it('counts running and waiting jobs separately', () => {
		expect(activeJobsSummary([{ state: 'running' }, { state: 'running' }])).toBe('2 running');
		expect(activeJobsSummary([{ state: 'running' }, { state: 'queued' }])).toBe(
			'1 running, 1 waiting'
		);
		expect(activeJobsSummary([{ state: 'queued' }])).toBe('1 waiting');
	});
});

describe('waitingLabel', () => {
	const at = '2026-12-09T05:56:25Z';
	const t = new Date(at).getTime();
	it('says how long a queued job has waited once it is a minute', () => {
		expect(waitingLabel({ created_at: at }, t + 30_000)).toBe('Waiting');
		expect(waitingLabel({ created_at: at }, t + 4 * 60_000 + 5_000)).toBe('Waiting 4 min');
		expect(waitingLabel({ created_at: at }, t + 125 * 60_000)).toBe('Waiting 2 h');
	});
	it('falls back to plain Waiting on a bad timestamp', () => {
		expect(waitingLabel({ created_at: 'nope' }, t)).toBe('Waiting');
	});
});
