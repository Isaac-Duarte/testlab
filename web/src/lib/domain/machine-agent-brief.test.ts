import { describe, expect, it } from 'vitest';
import type { Machine } from '#lib/api/types/Machine.js';
import {
	buildMachineAgentMarkdown,
	buildMachineCliSnippets,
	shellQuote
} from './machine-agent-brief.js';

function makeMachine(overrides: Partial<Machine> = {}): Machine {
	return {
		id: 'mach-1234',
		name: 'win11-test',
		owner_id: 'u-1',
		owner_login: 'alice@example.com',
		os: 'windows',
		os_variant: 'win11-24h2',
		provider: 'libvirt',
		node_id: 'kvm-1',
		node_name: 'kvm-main',
		backend_ref: 'tl-alice-win11-1234',
		state: 'running',
		resources: { vcpus: 4, memory_mib: 8192, disk_gib: 80 },
		packs: [
			{
				pack_id: 'p-1',
				pack_slug: 'endpoint-agent',
				pack_name: 'Endpoint Agent',
				profile_name: 'Prod',
				state: 'installed',
				healthy: true,
				deferred_start: false,
				version: '2.4.1',
				checked_at: '2026-12-12T10:00:00Z'
			}
		],
		ip_address: '192.168.122.42',
		notes: 'Repro for TLS proxy handshake.',
		shared: false,
		imported: false,
		created_at: '2026-12-10T10:00:00Z',
		expires_at: null,
		keep_running: false,
		last_activity_at: null,
		idle_stop_at: null,
		idle_stopped_hours: null,
		state_changed_at: '2026-12-12T09:00:00Z',
		disk_used_gib: 18,
		archive: null,
		network_condition: { mode: 'normal' },
		network_error: null,
		forked_from_machine_id: null,
		forked_from_machine_name: null,
		forked_from_snapshot: null,
		iso_boot: false,
		visibility: 'private',
		tags: [],
		shares: [],
		can_control: true,
		...overrides
	};
}

describe('machine-agent-brief', () => {
	it('quotes shell arguments only when needed', () => {
		expect(shellQuote('win11-test')).toBe('win11-test');
		expect(shellQuote('my test vm')).toBe("'my test vm'");
		expect(shellQuote("it's-a-vm")).toBe("'it'\\''s-a-vm'");
	});

	it('generates Windows PowerShell commands, screenshot, and pack listing for running Windows VMs', () => {
		const snippets = buildMachineCliSnippets(makeMachine());
		const ids = snippets.map((s) => s.id);
		expect(ids).toEqual(['inspect', 'snapshot', 'exec', 'screenshot', 'cp', 'software']);
		expect(snippets.find((s) => s.id === 'exec')?.command).toContain('Get-Service');
		expect(snippets.find((s) => s.id === 'cp')?.command).toBe(
			"labctl cp ./script.ps1 'win11-test:C:\\Temp\\script.ps1'"
		);
		expect(snippets.find((s) => s.id === 'software')?.command).toBe(
			'labctl software list win11-test'
		);
	});

	it('generates Linux shell commands and wait-guest for Ubuntu Server VMs', () => {
		const snippets = buildMachineCliSnippets(
			makeMachine({
				name: 'ubuntu-srv-1',
				os: 'linux',
				os_variant: 'ubuntu-24.04-server',
				state: 'stopped',
				packs: []
			})
		);
		const ids = snippets.map((s) => s.id);
		expect(ids).toEqual(['inspect', 'start', 'snapshot', 'exec', 'wait-guest', 'cp']);
		expect(snippets.find((s) => s.id === 'start')?.command).toBe('labctl start ubuntu-srv-1');
		expect(snippets.find((s) => s.id === 'exec')?.command).toContain('uname -a && uptime');
		expect(snippets.find((s) => s.id === 'cp')?.command).toBe(
			'labctl cp ./script.sh ubuntu-srv-1:/tmp/script.sh'
		);
	});

	it('quotes the full remote cp spec when machine name contains spaces', () => {
		const snippets = buildMachineCliSnippets(
			makeMachine({
				name: 'my test vm',
				os: 'linux',
				os_variant: 'ubuntu-24.04-desktop',
				packs: []
			})
		);
		expect(snippets.find((s) => s.id === 'cp')?.command).toBe(
			"labctl cp ./script.sh 'my test vm:/tmp/script.sh'"
		);
	});

	it('generates macOS shell commands cleanly', () => {
		const snippets = buildMachineCliSnippets(
			makeMachine({
				name: 'macos-ci',
				os: 'mac_os',
				os_variant: 'macos-26',
				provider: 'tart',
				packs: []
			})
		);
		expect(snippets.find((s) => s.id === 'exec')?.command).toContain('sw_vers && uptime');
		expect(snippets.find((s) => s.id === 'screenshot')?.command).toBe('labctl screenshot macos-ci');
	});

	it('omits guest and snapshot snippets for archived machines', () => {
		const snippets = buildMachineCliSnippets(makeMachine({ state: 'archived' }));
		expect(snippets.map((s) => s.id)).toEqual(['inspect']);
	});

	it('builds a complete, secret-free Markdown agent brief', () => {
		const md = buildMachineAgentMarkdown({
			machine: makeMachine({
				network_condition: { mode: 'isolated', group: 'lab1' }
			}),
			snapshotCount: 3,
			baseUrl: 'https://lab.example.com/'
		});

		expect(md).toContain('# Testlab machine: win11-test');
		expect(md).toContain('`mach-1234`');
		expect(md).toContain('Windows 11 (`win11-24h2`)');
		expect(md).toContain('PowerShell');
		expect(md).toContain('4 vCPU, 8 GB RAM, 80 GB disk');
		expect(md).toContain('Isolated (lab1)');
		expect(md).toContain('`192.168.122.42`');
		expect(md).toContain('**Snapshots:** 3');
		expect(md).toContain('https://lab.example.com/machines/mach-1234');
		expect(md).toContain('**Endpoint Agent** (`endpoint-agent`)');
		expect(md).toContain('Repro for TLS proxy handshake.');
		expect(md).toContain('`create_snapshot`');
		expect(md).toContain('`get_battery`');
		expect(md).toContain('`set_battery`');
		expect(md).toContain('`update_battery`');
		expect(md).toContain('`guest_exec`');
		expect(md).toContain('Guest credentials are omitted');
	});

	it('includes virtual battery state in the Markdown brief when enabled', () => {
		const md = buildMachineAgentMarkdown({
			machine: makeMachine({
				battery: {
					enabled: true,
					ac_online: false,
					present: true,
					charge_percent: 65,
					state: 'discharging',
					rate_mw: 14_000,
					design_capacity_mwh: 60_000,
					full_charge_capacity_mwh: 34_800,
					cycle_count: 920,
					design_voltage_mv: 11_400,
					voltage_mv: 11_050,
					warning_percent: 10,
					low_percent: 5,
					model: 'TL-BAT01',
					serial: 'TL000001',
					chemistry: 'LION',
					oem: 'Testlab'
				}
			})
		});
		expect(md).toContain('**Battery:** 65% discharging, on battery, 58% health (920 cycles)');
	});

	it('includes USB Wi-Fi attachment and MCP tools in the Markdown brief when attached', () => {
		const md = buildMachineAgentMarkdown({
			machine: makeMachine({
				wifi: {
					adapter_id: '1-9',
					vendor_id: '35bc',
					product_id: '0108',
					label: 'Realtek 802.11ax WLAN Adapter',
					active: true
				}
			})
		});
		expect(md).toContain('**USB Wi-Fi:** Realtek 802.11ax WLAN Adapter (`35bc:0108`, USB `1-9`)');
		expect(md).toContain('`attach_wifi`');
		expect(md).toContain('`detach_wifi`');
	});
});
