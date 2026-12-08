// SAMPLE DATA. labd has no agent-profile or agent-install endpoints yet (ADR-0002 #5, #13;
// the #12 help text is a real setting now, see #lib/api/settings.ts). Everything the UI shows about agent profiles comes from here,
// and every screen that uses it says so with a "Coming soon" banner or a disabled action.
// Replace these with API calls when the endpoints exist.
import type { OsKind } from '#lib/domain/catalog.js';

/** Agent install, reinstall, log collection: off until labd can do them. */
export const AGENT_ACTIONS_AVAILABLE = false;
export const AGENT_LATER = 'Coming in a later release';

export type InstallMethod =
	| { kind: 'automatic'; installer: string; command: string }
	| { kind: 'guided'; steps: string[] }
	| { kind: 'none' };

export interface AgentProfile {
	id: string;
	name: string;
	tenant: string;
	isDefault?: boolean;
	/** Masked; the real code is only revealed to admins, and every reveal is audited. */
	codeHint: string;
	methods: Record<'windows' | 'linux' | 'chrome_os' | 'mac_os', InstallMethod>;
	usedBy: number;
}

const WINDOWS: InstallMethod = {
	kind: 'automatic',
	installer: 'agent-x64.msi',
	command: 'msiexec /i agent-x64.msi /qn TENANT={tenant} CODE={code}'
};
const LINUX: InstallMethod = {
	kind: 'automatic',
	installer: 'agent-amd64.deb',
	command: 'sudo CU_TENANT={tenant} CU_CODE={code} apt-get install -y ./agent-amd64.deb'
};

export const SAMPLE_PROFILES: AgentProfile[] = [
	{
		id: 'default',
		name: 'Default lab profile',
		tenant: 'Lab tenant',
		isDefault: true,
		codeHint: '••••-••••-7Q2K',
		methods: { windows: WINDOWS, linux: LINUX, chrome_os: { kind: 'guided', steps: [] }, mac_os: { kind: 'none' } },
		usedBy: 5
	},
	{
		id: 'verbose',
		name: 'Verbose logging',
		tenant: 'Lab tenant',
		codeHint: '••••-••••-7Q2K',
		methods: { windows: WINDOWS, linux: LINUX, chrome_os: { kind: 'guided', steps: [] }, mac_os: { kind: 'none' } },
		usedBy: 1
	},
	{
		id: 'demo',
		name: 'Sales demo',
		tenant: 'Demo tenant',
		codeHint: '••••-••••-M4XP',
		methods: {
			windows: WINDOWS,
			linux: LINUX,
			chrome_os: {
				kind: 'guided',
				steps: [
					'Open the ControlUp Edge DX app from the shelf.',
					'Sign in with the demo tenant’s enrolment account.',
					'Check the device appears under Devices in the demo tenant.'
				]
			},
			mac_os: { kind: 'none' }
		},
		usedBy: 0
	}
];

export const NO_GUIDED_STEPS = {
	chrome_os: 'An admin hasn’t written the ChromeOS steps yet.',
	other: 'An admin hasn’t written the steps for this system yet.'
};

export function methodFor(p: AgentProfile, os: keyof AgentProfile['methods']): InstallMethod {
	return p.methods[os];
}

export function methodLabel(m: InstallMethod): string {
	return m.kind === 'automatic' ? `Automatic (${m.installer})` : m.kind === 'guided' ? 'Guided steps' : 'Installer needed';
}

/** Can the agent go on a machine of this kind at all (ADR-0002 #5)? */
export function agentSupport(kind: OsKind): 'automatic' | 'guided' | 'none' {
	if (kind === 'win' || kind === 'linux' || kind === 'gpu') return 'automatic';
	if (kind === 'cros') return 'guided';
	return 'none';
}

export const DEFAULT_CODE_HELP = `In ControlUp, open **Settings**, then **Agents**, then **Registration codes**.

- Pick the tenant the machines should report to.
- Copy the code next to *Lab devices*. It looks like \`ABCD-EFGH-7Q2K\`.
- Ask in [#controlup-lab](https://example.com/channels/controlup-lab) if you don’t have access.`;
