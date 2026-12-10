import { describe, expect, it } from 'vitest';
import type { AgentOsMethod } from '#lib/api/types/AgentOsMethod.js';
import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
import {
	DEFAULT_COMMANDS,
	DEFAULT_MACOS_COMMAND,
	agentLook,
	draftOf,
	draftProblem,
	fileSize,
	logsBlurb,
	methodInput,
	methodLabel,
	moveItem,
	missingFields,
	missingText,
	newDraft,
	noStepsText,
	shortSha,
	usableProfiles
} from './agent.js';

const om = (method: AgentOsMethod['method'], p: Partial<AgentOsMethod> = {}): AgentOsMethod => ({
	method,
	source: 'upload',
	download_url: '',
	installer: null,
	command: '',
	steps: [],
	...p
});

function profile(p: Partial<AgentProfile> = {}): AgentProfile {
	return {
		id: 'p1',
		name: 'Default lab profile',
		tenant: 'Lab tenant',
		code_set: true,
		group: null,
		proxy: null,
		proxy_test_ip: null,
		methods: {
			windows: om('automatic', { command: 'msiexec /i "{installer}"' }),
			linux: om('off'),
			mac_os: om('guided', { steps: ['Open the app'] })
		},
		machines: 0,
		created_at: '2026-12-01T10:00:00Z',
		updated_at: '2026-12-01T10:00:00Z',
		updated_by: 'dana@example.com',
		...p
	};
}

describe('agent helpers', () => {
	it('names methods and states in plain words', () => {
		expect(methodLabel('automatic')).toBe('Automatic');
		expect(methodLabel('guided')).toBe('Guided steps');
		expect(methodLabel('off')).toBe('Not available');
		expect(agentLook('installed').label).toBe('Installed');
		expect(agentLook('failed').cls).toBe('s-err');
		expect(agentLook('not_installed').cls).toBe('s-stop');
	});

	it('says who has to write missing guided steps', () => {
		expect(noStepsText()).toBe(
			'No steps for this system yet. An admin can add them under Agent profiles.'
		);
		// On Agent profiles itself, no pointer to Agent profiles.
		expect(noStepsText('editor')).not.toContain('Agent profiles');
	});

	it('offers only profiles that are on for the OS', () => {
		const ps = [
			profile(),
			profile({ id: 'p2', methods: { ...profile().methods, windows: om('off') } })
		];
		expect(usableProfiles(ps, 'windows').map((p) => p.id)).toEqual(['p1']);
		expect(usableProfiles(ps, 'linux')).toEqual([]);
		expect(usableProfiles(ps, 'mac_os')).toHaveLength(2);
		expect(usableProfiles(undefined, 'windows')).toEqual([]);
	});

	it('checks a draft before saving', () => {
		const d = newDraft();
		expect(draftProblem(d, true)).toMatch(/name/);
		d.name = 'Lab';
		d.tenant = 'lab.example.com';
		expect(draftProblem(d, true)).toMatch(/registration code/);
		expect(draftProblem(d, false)).toBe('');
		for (const t of [
			'https://lab.example.com',
			'lab.example.com/',
			'lab example.com',
			'"lab.example.com"'
		]) {
			d.tenant = t;
			expect(draftProblem(d, false)).toMatch(/without https:\/\/, slashes or spaces/);
		}
		d.tenant = '  Lab.Example.com ';
		expect(draftProblem(d, false)).toBe('');
		d.proxy_test_ip = '192.0.2.10';
		expect(draftProblem(d, false)).toMatch(/needs a proxy/);
		d.proxy = 'http://proxy';
		expect(draftProblem(d, false)).toMatch(/host:port/);
		d.proxy = 'proxy.example.com:8080';
		expect(draftProblem(d, false)).toBe('');
		d.methods.linux = {
			method: 'automatic',
			source: 'upload',
			download_url: '',
			command: ' ',
			steps: []
		};
		expect(draftProblem(d, false)).toMatch(/Linux/);
	});

	it('says which required fields a new profile still lacks', () => {
		const d = newDraft();
		expect(missingText(missingFields(d, true))).toBe(
			'Needs a name, the tenant and the registration code.'
		);
		d.name = 'Lab';
		expect(missingText(missingFields(d, true))).toBe('Needs the tenant and the registration code.');
		d.tenant = 'lab.example.com';
		expect(missingText(missingFields(d, true))).toBe('Needs the registration code.');
		expect(missingText(missingFields(d, false))).toBe('');
	});

	it('defaults Windows to downloading the latest installer from ControlUp', () => {
		const d = newDraft();
		expect(d.methods.windows.source).toBe('download');
		expect(d.methods.windows.download_url).toBe(
			'https://downloads.sip.controlup.com/agentmanagersetup.msi'
		);
		expect(d.methods.windows.command).toContain('DEVREGCODE="{code}"');
		expect(methodInput(d.methods.windows)).toMatchObject({
			source: 'download',
			download_url: d.methods.windows.download_url
		});
	});

	it('round-trips a profile into a draft and request input, dropping blank steps', () => {
		const d = draftOf(profile());
		expect(d.code).toBe('');
		d.methods.mac_os.steps.push('  ');
		expect(methodInput(d.methods.mac_os)).toEqual({
			method: 'guided',
			source: 'upload',
			command: '',
			steps: ['Open the app']
		});
	});

	it('moves steps and leaves the ends alone', () => {
		expect(moveItem(['a', 'b', 'c'], 0, 1)).toEqual(['b', 'a', 'c']);
		expect(moveItem(['a', 'b', 'c'], 2, -1)).toEqual(['a', 'c', 'b']);
		expect(moveItem(['a', 'b'], 0, -1)).toEqual(['a', 'b']);
	});

	it('formats installer facts', () => {
		expect(fileSize(512)).toBe('512 B');
		expect(fileSize(48.2 * 1024 * 1024)).toBe('48.2 MB');
		expect(fileSize(150 * 1024 * 1024)).toBe('150 MB');
		expect(shortSha('0123456789abcdef0123')).toBe('0123456789ab');
	});

	it('provides macOS automatic command and per-OS log blurbs', () => {
		expect(DEFAULT_COMMANDS.mac_os).toBe('sudo installer -pkg "{installer}" -target /');
		expect(DEFAULT_COMMANDS.mac_os).toBe(DEFAULT_MACOS_COMMAND);
		expect(logsBlurb('mac_os')).toContain('/Library/Logs');
		expect(logsBlurb('linux')).toContain('systemd');
		expect(logsBlurb('windows')).toContain('Event Log');
	});
});
