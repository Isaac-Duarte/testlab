// Pure builders for secret-free AI agent context briefs and OS-tailored labctl snippets
// on /machines/[id]. Never includes guest passwords or auth tokens.
import type { Machine } from '#lib/api/types/Machine.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import { batterySummaryLine } from './battery.js';
import { opensTerminal, osLabel } from './catalog.js';
import { gb } from './format.js';
import { netLabel } from './network.js';

export interface MachineBriefInput {
	machine: Machine;
	snapshotCount?: number;
	baseUrl?: string;
}

export interface MachineCliSnippet {
	id: string;
	label: string;
	command: string;
	scope: 'lab:read' | 'lab:vm' | 'lab:guest' | 'lab:packs';
}

interface GuestShellMeta {
	label: string;
	sampleExec: string;
	samplePush: (machineName: string) => string;
}

/** Minimal POSIX single-quoting when a machine name contains shell metacharacters or spaces. */
export function shellQuote(value: string): string {
	if (/^[A-Za-z0-9._:@/+=-]+$/.test(value)) return value;
	return `'${value.replace(/'/g, "'\\''")}'`;
}

function guestShellMeta(os: OsFamily): GuestShellMeta {
	switch (os) {
		case 'windows':
			return {
				label: 'PowerShell (`-s` defaults to PowerShell; `--shell cmd` for cmd.exe)',
				sampleExec: 'Get-Service | Select-Object -First 5 Name,Status',
				samplePush: (name) => `labctl cp ./script.ps1 ${shellQuote(`${name}:C:\\Temp\\script.ps1`)}`
			};
		case 'mac_os':
			return {
				label: 'POSIX shell (`/bin/sh` via `-s`)',
				sampleExec: 'sw_vers && uptime',
				samplePush: (name) => `labctl cp ./script.sh ${shellQuote(`${name}:/tmp/script.sh`)}`
			};
		case 'linux':
			return {
				label: 'POSIX shell (`/bin/sh` via `-s`)',
				sampleExec: 'uname -a && uptime',
				samplePush: (name) => `labctl cp ./script.sh ${shellQuote(`${name}:/tmp/script.sh`)}`
			};
	}
}

/**
 * Build verified, OS-tailored labctl quick commands for a machine.
 * Never references Bearer-blocked (403) human-only routes.
 */
export function buildMachineCliSnippets(machine: Machine): MachineCliSnippet[] {
	const target = shellQuote(machine.name);
	const shell = guestShellMeta(machine.os);
	const terminalOnly = opensTerminal(machine);
	const snippets: MachineCliSnippet[] = [
		{
			id: 'inspect',
			label: 'Inspect machine',
			command: `labctl machine ${target}`,
			scope: 'lab:read'
		}
	];

	if (machine.state === 'stopped' || machine.state === 'hibernated') {
		snippets.push({
			id: 'start',
			label: machine.state === 'hibernated' ? 'Resume machine' : 'Start machine',
			command: `labctl start ${target}`,
			scope: 'lab:vm'
		});
	}

	if (machine.state !== 'archived') {
		snippets.push({
			id: 'snapshot',
			label: 'Take snapshot',
			command: `labctl snapshot ${target} before-change --wait`,
			scope: 'lab:vm'
		});

		snippets.push({
			id: 'exec',
			label: machine.os === 'windows' ? 'Run PowerShell command' : 'Run shell command',
			command: `labctl exec ${target} -s -- "${shell.sampleExec}"`,
			scope: 'lab:guest'
		});

		if (terminalOnly) {
			snippets.push({
				id: 'wait-guest',
				label: 'Wait for guest agent',
				command: `labctl wait-guest ${target}`,
				scope: 'lab:guest'
			});
		} else {
			snippets.push({
				id: 'screenshot',
				label: 'Capture screenshot',
				command: `labctl screenshot ${target}`,
				scope: 'lab:guest'
			});
		}

		snippets.push({
			id: 'cp',
			label: 'Copy file into guest',
			command: shell.samplePush(machine.name),
			scope: 'lab:guest'
		});

		const activePacks = machine.packs.filter((p) => p.state !== 'not_installed');
		if (activePacks.length > 0) {
			snippets.push({
				id: 'software',
				label: 'List software packs',
				command: `labctl software list ${target}`,
				scope: 'lab:packs'
			});
		}
	}

	return snippets;
}

/**
 * Build a concise, secret-free Markdown context brief for handing this machine to an AI agent.
 * Omits guest credentials by design.
 */
export function buildMachineAgentMarkdown({
	machine,
	snapshotCount,
	baseUrl
}: MachineBriefInput): string {
	const shell = guestShellMeta(machine.os);
	const cleanBase = baseUrl?.trim().replace(/\/+$/, '') || '';
	const activePacks = machine.packs.filter((p) => p.state !== 'not_installed');
	const snippets = buildMachineCliSnippets(machine);
	const notes = machine.notes.trim();

	const lines: string[] = [
		`# Testlab machine: ${machine.name}`,
		'',
		`- **Machine ID:** \`${machine.id}\``,
		`- **Name:** \`${machine.name}\``,
		`- **Operating system:** ${osLabel(machine)} (\`${machine.os_variant}\`)`,
		`- **Guest shell:** ${shell.label}`,
		`- **State:** \`${machine.state}\``,
		`- **Compute node:** ${machine.node_name || machine.node_id}`,
		`- **Resources:** ${machine.resources.vcpus} vCPU, ${gb(machine.resources.memory_mib)} RAM, ${machine.resources.disk_gib} GB disk`,
		`- **Network:** ${netLabel(machine.network_condition)}`
	];

	if (machine.battery?.enabled) {
		lines.push(`- **Battery:** ${batterySummaryLine(machine.battery)}`);
	}
	if (machine.wifi) {
		lines.push(
			`- **USB Wi-Fi:** ${machine.wifi.label} (\`${machine.wifi.vendor_id}:${machine.wifi.product_id}\`, USB \`${machine.wifi.adapter_id}\`)`
		);
	}
	if (machine.ip_address) {
		lines.push(`- **IP address:** \`${machine.ip_address}\``);
	}
	if (snapshotCount !== undefined) {
		lines.push(`- **Snapshots:** ${snapshotCount}`);
	}
	if (cleanBase) {
		lines.push(`- **Portal URL:** ${cleanBase}/machines/${encodeURIComponent(machine.id)}`);
	}

	if (activePacks.length > 0) {
		lines.push('', '## Installed software packs', '');
		for (const p of activePacks) {
			const parts = [
				`**${p.pack_name}** (\`${p.pack_slug}\`)`,
				`state: \`${p.state}\``,
				p.version ? `version: \`${p.version}\`` : null,
				p.profile_name ? `profile: ${p.profile_name}` : null
			].filter(Boolean);
			lines.push(`- ${parts.join(' · ')}`);
		}
	}

	if (notes) {
		lines.push('', '## Notes', '', notes);
	}

	lines.push(
		'',
		'## MCP tools',
		'',
		'- **Lifecycle & snapshots (`lab:read`, `lab:vm`):** `get_machine`, `start_machine`, `create_snapshot`, `revert_snapshot`, `set_network_condition`, `get_thermal_sensors`, `set_thermal_sensors`, `update_thermal_sensor`, `get_battery`, `set_battery`, `update_battery`, `list_wifi_adapters`, `get_wifi`, `attach_wifi`, `detach_wifi`',
		'- **Guest automation (`lab:guest`):** `guest_wait`, `guest_exec`, `guest_screenshot`, `guest_ui_tree`, `guest_act`, `guest_push_file`, `guest_pull_file`, `guest_unlock`',
		'- **Software packs & runbooks (`lab:packs`):** `check_pack_health`, `collect_pack_logs`, `run_pack_action`, `run_runbook`',
		'',
		'## CLI quick commands (`labctl`)',
		'',
		'```sh',
		...snippets.map((s) => `# ${s.label}\n${s.command}`),
		'```',
		'',
		'## Safety',
		'',
		'- Take a snapshot before risky or destructive changes so the machine can be reverted cleanly.',
		'- Guest credentials are omitted from this brief; use `guest_exec` or `guest_unlock` instead of requesting passwords.'
	);

	return lines.join('\n');
}
