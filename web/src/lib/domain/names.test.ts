import { describe, expect, it } from 'vitest';
import {
	batchNames,
	checkBatchNames,
	checkMachineName,
	checkSnapshotName,
	firstFree,
	slugify,
	stampedName,
	suggestName
} from './names.js';

describe('machine names (labd validate_name)', () => {
	it('accepts a good name', () => {
		expect(checkMachineName('win11-dana', [])).toMatchObject({ ok: true });
		expect(checkMachineName('  ubuntu.srv_01  ', [])).toMatchObject({ ok: true });
	});
	it('asks for a name when empty', () => {
		expect(checkMachineName('   ', [])).toEqual({ ok: false, message: 'Enter a name.' });
	});
	it('suggests a fix for bad characters or a bad start', () => {
		const r = checkMachineName('My Machine!', []);
		expect(r.ok).toBe(false);
		expect(r.ok === false && r.suggestion).toBe('my-machine');
		const r2 = checkMachineName('-dash-first', []);
		expect(r2.ok === false && r2.suggestion).toBe('dash-first');
	});
	it('limits length to 48', () => {
		const r = checkMachineName('a'.repeat(49), []);
		expect(r.ok === false && r.suggestion).toBe('a'.repeat(48));
		expect(checkMachineName('a'.repeat(48), [])).toMatchObject({ ok: true });
	});
	it('must be unique among your machines, and offers the next free one', () => {
		const r = checkMachineName('win11-dana', ['win11-dana', 'win11-dana-2']);
		expect(r).toEqual({
			ok: false,
			message: 'You already have a machine named “win11-dana”. Try “win11-dana-3”.',
			suggestion: 'win11-dana-3'
		});
		// Matches Postgres LOWER(name) uniqueness case-insensitively.
		const ci = checkMachineName('Win11-Dana', ['win11-dana', 'WIN11-DANA-2']);
		expect(ci).toEqual({
			ok: false,
			message: 'You already have a machine named “Win11-Dana”. Try “Win11-Dana-3”.',
			suggestion: 'Win11-Dana-3'
		});
	});
});

describe('suggestions', () => {
	it('slugifies', () => {
		expect(slugify('  Hello,  World  ')).toBe('hello-world');
		expect(slugify('__x__')).toBe('x');
	});
	it('suggests prefix-login, unique', () => {
		expect(suggestName('win11', 'dana@example.com', [])).toBe('win11-dana');
		expect(suggestName('win11', 'dana@example.com', ['win11-dana'])).toBe('win11-dana-2');
		expect(firstFree('x', ['x', 'x-2'])).toBe('x-3');
	});
	it('stamps snapshot names with local month, day, hour, minute', () => {
		expect(stampedName('before-reset', new Date(2026, 11, 8, 9, 5))).toBe('before-reset-1208-0905');
	});
});

describe('batch names (several at once)', () => {
	it('names them base-1 to base-N and checks each', () => {
		expect(batchNames(' agent ', 3)).toEqual(['agent-1', 'agent-2', 'agent-3']);
		expect(checkBatchNames('agent', 3, [])).toEqual({
			ok: true,
			message: 'Creates agent-1 to agent-3.'
		});
		expect(checkBatchNames('agent', 3, ['agent-2'])).toMatchObject({
			ok: false,
			message: 'You already have “agent-2”. Try “agent2”.',
			suggestion: 'agent2'
		});
		expect(checkBatchNames('Agent', 2, ['agent-1'])).toMatchObject({
			ok: false,
			message: 'You already have “Agent-1”. Try “Agent2”.',
			suggestion: 'Agent2'
		});
		expect(checkBatchNames('x'.repeat(47), 10, [])).toMatchObject({
			ok: false,
			suggestion: 'x'.repeat(45)
		});
		expect(checkBatchNames('bad name', 2, [])).toMatchObject({ ok: false, suggestion: 'bad-name' });
	});
});

describe('snapshot names', () => {
	it('checks characters, length and uniqueness', () => {
		expect(checkSnapshotName('before-update')).toMatchObject({ ok: true });
		expect(checkSnapshotName('')).toMatchObject({ ok: false });
		expect(checkSnapshotName('before update')).toMatchObject({
			ok: false,
			suggestion: 'before-update'
		});
		expect(checkSnapshotName('x'.repeat(65))).toMatchObject({ ok: false });
		expect(checkSnapshotName('clean', ['clean'])).toMatchObject({
			ok: false,
			suggestion: 'clean-2'
		});
	});
});
