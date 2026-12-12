import { readFileSync } from 'node:fs';
import { compile } from 'svelte/compiler';
import { render } from 'svelte/server';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cuaApi, type HitlApproval, type HitlMachineState } from '#lib/api/cua.js';
import QueryTestWrapper from '#lib/test-query-wrapper.svelte';
import HitlBanner from './HitlBanner.svelte';
import {
	activePendingApproval,
	hitlStatusLook,
	normalizeHitlNote,
	performHitlResume,
	performHitlTakeover
} from './hitl.js';

const PENDING_APPROVAL: HitlApproval = {
	id: 'ap-98765432-1111-4444-8888-000000000001',
	machine_id: 'm-cua-1',
	status: 'pending',
	reason: 'Complete the hardware MFA prompt before continuing checkout',
	console_url: '/machines/m-cua-1',
	created_at: '2026-12-12T03:00:00Z',
	resolved_at: null
};

const PAUSED_STATE: HitlMachineState = {
	paused: true,
	active_approval_id: PENDING_APPROVAL.id,
	verifier_locked: false,
	approvals: [PENDING_APPROVAL]
};

const IDLE_STATE: HitlMachineState = {
	paused: false,
	verifier_locked: false,
	approvals: []
};

afterEach(() => {
	vi.restoreAllMocks();
});

describe('HitlBanner helpers & SSR render', () => {
	it('selects the active pending approval and maps HITL statuses to shape + label', () => {
		expect(activePendingApproval(IDLE_STATE)).toBeNull();
		expect(activePendingApproval(PAUSED_STATE)?.id).toBe(PENDING_APPROVAL.id);
		expect(hitlStatusLook('pending')).toEqual({
			tone: 'pause',
			shape: 'bars',
			label: 'Awaiting human'
		});
		expect(hitlStatusLook('pending', true)).toEqual({
			tone: 'busy',
			shape: 'bars',
			label: 'Operator in control'
		});
		expect(hitlStatusLook('approved').label).toBe('Approved');
		expect(hitlStatusLook('denied').tone).toBe('err');
		expect(hitlStatusLook('expired')).toEqual({
			tone: 'stop',
			shape: 'square',
			label: 'Expired'
		});
		expect(normalizeHitlNote('   ')).toBeUndefined();
		expect(normalizeHitlNote('  MFA passed  ')).toBe('MFA passed');

		// activePendingApproval falls back to the first pending approval when active_approval_id is
		// absent or already resolved, and returns null when none are pending.
		expect(activePendingApproval(undefined)).toBeNull();
		expect(
			activePendingApproval({
				paused: true,
				active_approval_id: 'resolved-id',
				verifier_locked: false,
				approvals: [
					{ ...PENDING_APPROVAL, id: 'resolved-id', status: 'approved' },
					PENDING_APPROVAL
				]
			})?.id
		).toBe(PENDING_APPROVAL.id);
		expect(
			activePendingApproval({
				paused: false,
				verifier_locked: false,
				approvals: [{ ...PENDING_APPROVAL, status: 'denied' }]
			})
		).toBeNull();
	});

	it('compiles HitlBanner.svelte for client mode with zero compiler warnings', () => {
		const source = readFileSync(new URL('./HitlBanner.svelte', import.meta.url), 'utf8');
		const compiled = compile(source, { generate: 'client', filename: 'HitlBanner.svelte' });
		expect(compiled.warnings).toEqual([]);
	});

	it('renders nothing when there is no active pending HITL approval or verifier lock', () => {
		const { body } = render(QueryTestWrapper, {
			props: { component: HitlBanner, props: { machineId: 'm-cua-1', initialState: IDLE_STATE } }
		});
		expect(body.replace(/<!--[\s\S]*?-->/g, '').trim()).toBe('');
	});

	it('renders the takeover banner with StatusBadge, reason, summary, and action buttons', () => {
		const { body } = render(QueryTestWrapper, {
			props: {
				component: HitlBanner,
				props: {
					machineId: 'm-cua-1',
					machineName: 'win11-cua',
					initialState: PAUSED_STATE,
					actionSummary: 'Next step: submit payment form in Chrome'
				}
			}
		});
		expect(body).toContain('aria-label="Human takeover request"');
		expect(body).toContain(`for="hitl-note-${PENDING_APPROVAL.id}"`);
		expect(body).toContain(`id="hitl-note-${PENDING_APPROVAL.id}"`);
		expect(body).toContain('#ap-98765');
		expect(body).toContain('Awaiting human');
		expect(body).toContain('Automated input paused');
		expect(body).toContain('Complete the hardware MFA prompt before continuing checkout');
		expect(body).toContain('Next step: submit payment form in Chrome');
		expect(body).toContain('Take over');
		expect(body).toContain('Approve &amp; resume');
		expect(body).toContain('Deny &amp; resume');
	});

	it('adapts labels for inConsole mode and hides controls when canAct is false', () => {
		const inConsole = render(QueryTestWrapper, {
			props: {
				component: HitlBanner,
				props: {
					machineId: 'm-cua-1',
					inConsole: true,
					initialState: PAUSED_STATE
				}
			}
		});
		expect(inConsole.body).toContain('console-mode');
		expect(inConsole.body).toContain('Take over screen');

		const readOnly = render(QueryTestWrapper, {
			props: {
				component: HitlBanner,
				props: {
					machineId: 'm-cua-1',
					canAct: false,
					initialState: PAUSED_STATE
				}
			}
		});
		expect(readOnly.body).toContain(
			'Only someone with access to this machine can take over or resume it.'
		);
		expect(readOnly.body).not.toContain('Approve &amp; resume');
		expect(readOnly.body).not.toContain('Deny &amp; resume');
	});

	it('renders a compact verifier notice when verifier_locked is true without a HITL approval', () => {
		const { body } = render(QueryTestWrapper, {
			props: {
				component: HitlBanner,
				props: {
					machineId: 'm-cua-1',
					initialState: { ...IDLE_STATE, paused: true, verifier_locked: true }
				}
			}
		});
		expect(body).toContain('role="status"');
		expect(body).toContain('aria-label="Verifier runbook active"');
		expect(body).toContain('Verifying');
		expect(body).toContain('Verifier runbook is running');
	});

	it('executes takeoverHitl and resumeHitl (approved and denied) with trimmed notes', async () => {
		const takeoverSpy = vi.spyOn(cuaApi, 'takeoverHitl').mockResolvedValue({ ...PENDING_APPROVAL });
		const resumeSpy = vi.spyOn(cuaApi, 'resumeHitl').mockImplementation((_m, _a, req) =>
			Promise.resolve({
				...PENDING_APPROVAL,
				status: req.approved ? 'approved' : 'denied',
				resolved_at: '2026-12-12T03:05:00Z',
				resolved_by: 'dana@example.com'
			})
		);
		const onTakeover = vi.fn();
		const onResolved = vi.fn();

		const taken = await performHitlTakeover('m-cua-1', PENDING_APPROVAL.id, onTakeover);
		expect(takeoverSpy).toHaveBeenCalledWith('m-cua-1', PENDING_APPROVAL.id);
		expect(onTakeover).toHaveBeenCalledWith(taken);

		const approved = await performHitlResume(
			'm-cua-1',
			PENDING_APPROVAL.id,
			true,
			'  Completed 2FA  ',
			onResolved
		);
		expect(resumeSpy).toHaveBeenCalledWith('m-cua-1', PENDING_APPROVAL.id, {
			approved: true,
			note: 'Completed 2FA'
		});
		expect(approved.status).toBe('approved');
		expect(onResolved).toHaveBeenCalledWith(approved);

		const denied = await performHitlResume('m-cua-1', PENDING_APPROVAL.id, false, '   ');
		expect(resumeSpy).toHaveBeenLastCalledWith('m-cua-1', PENDING_APPROVAL.id, {
			approved: false
		});
		expect(denied.status).toBe('denied');
	});

	it('propagates API errors from takeover and resume without invoking success callbacks', async () => {
		vi.spyOn(cuaApi, 'takeoverHitl').mockRejectedValue(new Error('takeover failed'));
		vi.spyOn(cuaApi, 'resumeHitl').mockRejectedValue(new Error('resume failed'));
		const onTakeover = vi.fn();
		const onResolved = vi.fn();

		await expect(performHitlTakeover('m-cua-1', PENDING_APPROVAL.id, onTakeover)).rejects.toThrow(
			'takeover failed'
		);
		await expect(
			performHitlResume('m-cua-1', PENDING_APPROVAL.id, true, 'ok', onResolved)
		).rejects.toThrow('resume failed');

		expect(onTakeover).not.toHaveBeenCalled();
		expect(onResolved).not.toHaveBeenCalled();
	});
});
