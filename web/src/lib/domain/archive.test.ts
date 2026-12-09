import { describe, expect, it } from 'vitest';
import { archived, job, machine } from '#lib/test-fixtures.js';
import { archiveBlocker, isArchived, snapshotFate, splitArchived } from './archive.js';
import { JOB_NAMES, jobTitle, machineStatus } from './status.js';

describe('archived machines (WP-18)', () => {
	it('badge: Archived, with its own shape (not the Stopped square)', () => {
		expect(machineStatus('archived')).toEqual({
			tone: 'stop',
			shape: 'diamond',
			label: 'Archived'
		});
		expect(machineStatus('stopped').shape).toBe('square');
	});

	it('a running archive or restore job wins over the state', () => {
		expect(machineStatus('running', job({ kind: 'archive_machine' })).label).toBe('Archiving');
		expect(machineStatus('archived', job({ kind: 'restore_machine' })).label).toBe('Restoring');
		expect(jobTitle(job({ kind: 'archive_machine' }), 'win10-old')).toBe('Archiving win10-old');
		expect(JOB_NAMES.restore_machine).toBe('Restore machine');
		expect(JOB_NAMES.backup_image).toBe('Back up image');
	});

	it('Archive is offered for machines Testlab made that are settled, not otherwise', () => {
		expect(archiveBlocker(machine({ state: 'running' }))).toBeUndefined();
		expect(archiveBlocker(machine({ state: 'stopped' }))).toBeUndefined();
		expect(archiveBlocker(machine({ state: 'stopped' }), true)).toMatch(/Wait/);
		expect(archiveBlocker(machine({ imported: true }))).toMatch(
			/Imported machines can’t be archived/
		);
		expect(archiveBlocker(machine({ state: 'creating' }))).toBeDefined();
		expect(archiveBlocker(archived())).toMatch(/already archived/);
	});

	it('keeps archived machines out of the normal lists', () => {
		const a = archived();
		const r = machine();
		expect(isArchived(a)).toBe(true);
		expect(splitArchived([r, a])).toEqual({ onHost: [r], archived: [a] });
	});

	it('says what happens to snapshots: folded in, names kept', () => {
		expect(snapshotFate([])).toMatch(/no snapshots/);
		expect(snapshotFate(['clean'])).toMatch(
			/^Its snapshot “clean” is folded into the archived disk/
		);
		const many = snapshotFate(['clean', 'a', 'b', 'c', 'd']);
		expect(many).toContain('Its 5 snapshots (“clean”, “a”, “b” and 2 more)');
		expect(snapshotFate(undefined)).toMatch(/folded into the archived disk/);
	});
});
