// Verified host setup recipes for preparing Linux KVM (`libvirt`) and macOS (`tart`) worker nodes.
// Package names, services, groups, and doctor checks match `crates/lab-node-bin/src/doctor/`,
// `crates/lab-libvirt/`, `crates/lab-node-worker/src/seed.rs`, and `deploy/install-node.sh`.

export type NodeSetupDistroId = 'ubuntu-debian' | 'fedora-rhel' | 'arch' | 'opensuse' | 'macos';
export type NodeSetupProvider = 'libvirt' | 'tart';
export type NodePackageManager = 'apt' | 'dnf' | 'pacman' | 'zypper' | 'brew';

export interface NodeSetupRecipe {
	id: NodeSetupDistroId;
	label: string;
	provider: NodeSetupProvider;
	packageManager: NodePackageManager;
	summary: string;
	usesSudo: boolean;
	packagesCommand: string;
	packagesSummary: string;
	postInstallTitle: string;
	postInstallSummary: string;
	postInstallCommand: string;
	verifyCommand: string;
	notes: readonly string[];
}

export interface NodeSetupStep {
	id: 'packages' | 'host-setup' | 'install' | 'verify';
	title: string;
	summary: string;
	command: string;
	copyLabel: string;
	ariaLabel: string;
	downloadHref?: string;
	downloadFilename?: string;
	downloadLabel?: string;
}

/** Public unauthenticated endpoint on `labd` serving the embedded `deploy/install-node.sh`. */
export const INSTALL_NODE_SCRIPT_PATH = '/api/node/install-node.sh';

export interface NodeSetupMarkdownOptions {
	serverUrl?: string;
	joinCommand?: string;
}

export interface InlineCodeSegment {
	code: boolean;
	text: string;
}

/** Split prose containing backtick-wrapped tokens into plain text and inline code spans. */
export function splitInlineCode(input: string): InlineCodeSegment[] {
	const out: InlineCodeSegment[] = [];
	const re = /`([^`]+)`/g;
	let last = 0;
	for (const match of input.matchAll(re)) {
		const idx = match.index;
		if (idx > last) {
			out.push({ code: false, text: input.slice(last, idx) });
		}
		const codeText = match[1];
		if (codeText !== undefined) {
			out.push({ code: true, text: codeText });
		}
		last = idx + match[0].length;
	}
	if (last < input.length) {
		out.push({ code: false, text: input.slice(last) });
	}
	return out;
}

const DEFAULT_SERVER_URL = 'https://testlab.example.com';

const LINUX_HOST_SETUP_CMD = [
	'sudo systemctl enable --now libvirtd.service',
	'sudo virsh -c qemu:///system net-start default 2>/dev/null || true',
	'sudo virsh -c qemu:///system net-autostart default',
	'sudo usermod -aG kvm,libvirt "$USER"'
].join('\n');

const LINUX_DOCKER_NOTE =
	'On hosts running Docker, `sudo lab-node join` installs `testlab-docker-user.service` automatically so `virbr0` traffic passes Docker’s `DOCKER-USER` chain.';

const LINUX_HARDWARE_NOTE =
	'Enable CPU virtualization (`VT-x` or `AMD-V`) in BIOS/UEFI and keep at least 100 GB free disk space for cached base images and VMs.';

const DISTRO_ORDER: readonly NodeSetupDistroId[] = [
	'ubuntu-debian',
	'fedora-rhel',
	'arch',
	'opensuse',
	'macos'
];

const RECIPE_BY_ID: Record<NodeSetupDistroId, NodeSetupRecipe> = {
	'ubuntu-debian': {
		id: 'ubuntu-debian',
		label: 'Ubuntu / Debian',
		provider: 'libvirt',
		packageManager: 'apt',
		summary: 'Linux KVM · apt (x86_64)',
		usesSudo: true,
		packagesSummary:
			'KVM/libvirt, `qemu-img` (`qemu-utils`), UEFI Secure Boot (`ovmf`), virtual TPM 2.0 (`swtpm`), seed ISO builder (`xorriso`), traffic shaping (`iproute2`), and `minisign`.',
		packagesCommand: [
			'sudo apt-get update && sudo apt-get install -y \\',
			'  qemu-system-x86 libvirt-daemon-system libvirt-clients \\',
			'  qemu-utils ovmf swtpm swtpm-tools xorriso iproute2 minisign curl'
		].join('\n'),
		postInstallTitle: 'Enable libvirt, virbr0, and groups',
		postInstallSummary:
			'Starts `libvirtd`, enables the `default` NAT bridge (`virbr0`), and grants `kvm`/`libvirt` access.',
		postInstallCommand: LINUX_HOST_SETUP_CMD,
		verifyCommand: 'sudo lab-node doctor',
		notes: [
			LINUX_HARDWARE_NOTE,
			LINUX_DOCKER_NOTE,
			'Re-login (or run `newgrp libvirt`) after `usermod` if running `lab-node doctor` without `sudo`. `lab-node join` runs as root and creates the dedicated `lab-node` service user.'
		]
	},
	'fedora-rhel': {
		id: 'fedora-rhel',
		label: 'Fedora / RHEL',
		provider: 'libvirt',
		packageManager: 'dnf',
		summary: 'Linux KVM · dnf (Fedora, RHEL, Rocky)',
		usesSudo: true,
		packagesSummary:
			'KVM/libvirt, `qemu-img`, UEFI Secure Boot (`edk2-ovmf`), virtual TPM 2.0 (`swtpm`), seed ISO builder (`xorriso`), traffic shaping (`iproute`), and `minisign`.',
		packagesCommand: [
			'sudo dnf install -y \\',
			'  qemu-kvm libvirt qemu-img edk2-ovmf \\',
			'  swtpm swtpm-tools xorriso iproute minisign curl'
		].join('\n'),
		postInstallTitle: 'Enable libvirt, virbr0, and groups',
		postInstallSummary:
			'Starts `libvirtd`, enables the `default` NAT bridge (`virbr0`), and grants `kvm`/`libvirt` access.',
		postInstallCommand: LINUX_HOST_SETUP_CMD,
		verifyCommand: 'sudo lab-node doctor',
		notes: [
			'On RHEL, Rocky, or AlmaLinux, enable EPEL first if `minisign` is not in base repos (`sudo dnf install -y epel-release`).',
			LINUX_DOCKER_NOTE,
			LINUX_HARDWARE_NOTE
		]
	},
	arch: {
		id: 'arch',
		label: 'Arch Linux',
		provider: 'libvirt',
		packageManager: 'pacman',
		summary: 'Linux KVM · pacman',
		usesSudo: true,
		packagesSummary:
			'KVM/libvirt (`qemu-base`, `libvirt`, `dnsmasq`), `qemu-img`, UEFI Secure Boot (`edk2-ovmf`), virtual TPM 2.0 (`swtpm`), `xorriso`, `iproute2`, and `minisign`.',
		packagesCommand: [
			'sudo pacman -S --needed \\',
			'  qemu-base libvirt dnsmasq qemu-img edk2-ovmf \\',
			'  swtpm xorriso iproute2 minisign curl'
		].join('\n'),
		postInstallTitle: 'Enable libvirt, virbr0, and groups',
		postInstallSummary:
			'Starts `libvirtd`, enables the `default` NAT bridge (`virbr0`), and grants `kvm`/`libvirt` access.',
		postInstallCommand: LINUX_HOST_SETUP_CMD,
		verifyCommand: 'sudo lab-node doctor',
		notes: [
			'Arch’s `edk2-ovmf` ships an empty Secure Boot NVRAM template; `lab-node` enrolls Microsoft UEFI keys automatically on first Windows 11 boot.',
			LINUX_DOCKER_NOTE,
			'Re-login (or run `newgrp libvirt`) after `usermod` if running `lab-node doctor` without `sudo`.'
		]
	},
	opensuse: {
		id: 'opensuse',
		label: 'openSUSE',
		provider: 'libvirt',
		packageManager: 'zypper',
		summary: 'Linux KVM · zypper (Tumbleweed / Leap)',
		usesSudo: true,
		packagesSummary:
			'KVM/libvirt, `qemu-img` (`qemu-tools`), UEFI Secure Boot (`qemu-ovmf-x86_64`), virtual TPM 2.0 (`swtpm`), `xorriso`, `dnsmasq`, `iproute2`, and `minisign`.',
		packagesCommand: [
			'sudo zypper install -y \\',
			'  qemu-kvm libvirt libvirt-daemon-qemu libvirt-client \\',
			'  qemu-tools qemu-ovmf-x86_64 swtpm xorriso dnsmasq iproute2 minisign curl'
		].join('\n'),
		postInstallTitle: 'Enable libvirt, virbr0, and groups',
		postInstallSummary:
			'Starts `libvirtd`, enables the `default` NAT bridge (`virbr0`), and grants `kvm`/`libvirt` access.',
		postInstallCommand: LINUX_HOST_SETUP_CMD,
		verifyCommand: 'sudo lab-node doctor',
		notes: [
			LINUX_HARDWARE_NOTE,
			LINUX_DOCKER_NOTE,
			'Re-login (or run `newgrp libvirt`) after `usermod` if running `lab-node doctor` without `sudo`.'
		]
	},
	macos: {
		id: 'macos',
		label: 'macOS',
		provider: 'tart',
		packageManager: 'brew',
		summary: 'Apple Silicon · Homebrew + Tart (arm64)',
		usesSudo: false,
		packagesSummary: 'Installs Tart (Apple `Virtualization.framework` CLI) and `minisign`.',
		packagesCommand: 'brew install cirruslabs/cli/tart minisign',
		postInstallTitle: 'Disable AC sleep and pull a base image',
		postInstallSummary:
			'Keeps running VMs online on AC power and caches the base OCI image (~25–30 GB once; clones use instant APFS copy-on-write).',
		postInstallCommand: [
			'sudo pmset -c sleep 0',
			'tart pull ghcr.io/cirruslabs/macos-tahoe-base:latest'
		].join('\n'),
		verifyCommand: 'lab-node doctor',
		notes: [
			'Requires Apple Silicon (M1 or newer) running macOS 15+ on an APFS volume with 100+ GB free (32–48 GB unified memory recommended).',
			'Run `lab-node join` without `sudo` so the LaunchAgent runs in your user GUI session with access to `~/.tart` and Apple `Virtualization.framework`.',
			'Apple caps concurrent macOS VMs at 2 per host (`max_vms` defaults to `1` and clamps to `1..=2`).'
		]
	}
};

export const NODE_SETUP_RECIPES: readonly NodeSetupRecipe[] = DISTRO_ORDER.map(
	(id) => RECIPE_BY_ID[id]
);

export const NODE_SETUP_DISTRO_OPTIONS: { value: NodeSetupDistroId; label: string }[] =
	NODE_SETUP_RECIPES.map((r) => ({ value: r.id, label: r.label }));

export function getNodeSetupRecipe(distroId: NodeSetupDistroId): NodeSetupRecipe {
	return RECIPE_BY_ID[distroId];
}

/** Choose an appropriate distro tab when the user pins a provider in Add Node. */
export function defaultDistroForProvider(
	provider: '' | NodeSetupProvider,
	current?: NodeSetupDistroId
): NodeSetupDistroId {
	if (provider === 'tart') return 'macos';
	if (provider === 'libvirt') {
		if (current && getNodeSetupRecipe(current).provider === 'libvirt') {
			return current;
		}
		return 'ubuntu-debian';
	}
	return current ?? 'ubuntu-debian';
}

function normalizeServerUrl(serverUrl?: string): string {
	const trimmed = serverUrl?.trim() ?? '';
	return trimmed ? trimmed.replace(/\/+$/, '') : DEFAULT_SERVER_URL;
}

/**
 * Copyable command to download `install-node.sh` directly from the controller and install the
 * signed `lab-node` binary on the target platform — no repository checkout required.
 */
export function buildInstallBinaryCommand(
	distroId: NodeSetupDistroId,
	serverUrl?: string,
	joinToken?: string
): string {
	const recipe = getNodeSetupRecipe(distroId);
	const url = normalizeServerUrl(serverUrl);
	const scriptUrl = `${url}${INSTALL_NODE_SCRIPT_PATH}`;
	const token = joinToken?.trim() || '<join-token>';
	const runLine = recipe.usesSudo
		? `  printf '%s\\n' '${token}' | sudo ./install-node.sh --server-url ${url} --token-stdin`
		: `  printf '%s\\n' '${token}' | ./install-node.sh --install-dir /opt/homebrew/bin --server-url ${url} --token-stdin`;
	return [
		`curl -fsSL ${scriptUrl} -o install-node.sh && \\`,
		'  chmod +x install-node.sh && \\',
		runLine
	].join('\n');
}

/** Ordered copyable command steps rendered in the Nodes setup guide UI. */
export function buildNodeSetupSteps(
	distroId: NodeSetupDistroId,
	options?: { serverUrl?: string; joinToken?: string }
): NodeSetupStep[] {
	const recipe = getNodeSetupRecipe(distroId);
	const installCmd = buildInstallBinaryCommand(distroId, options?.serverUrl, options?.joinToken);
	return [
		{
			id: 'packages',
			title: '1. Install packages',
			summary: recipe.packagesSummary,
			command: recipe.packagesCommand,
			copyLabel: `${recipe.label} package install command`,
			ariaLabel: `${recipe.label} package install command`
		},
		{
			id: 'host-setup',
			title: `2. ${recipe.postInstallTitle}`,
			summary: recipe.postInstallSummary,
			command: recipe.postInstallCommand,
			copyLabel: `${recipe.label} host setup commands`,
			ariaLabel: `${recipe.label} host setup commands`
		},
		{
			id: 'install',
			title: '3. Install signed lab-node binary',
			summary:
				recipe.provider === 'tart'
					? 'Downloads `install-node.sh` and the signed `lab-node` binary from this controller (authenticated with your join token), verifies the `.minisig` Ed25519 signature via `minisign`, and installs `/opt/homebrew/bin/lab-node`.'
					: 'Downloads `install-node.sh` and the signed `lab-node` binary from this controller (authenticated with your join token), verifies the `.minisig` Ed25519 signature via `minisign`, and installs `/usr/local/bin/lab-node`.',
			command: installCmd,
			copyLabel: `${recipe.label} binary install command`,
			ariaLabel: `${recipe.label} binary install command`,
			downloadHref: INSTALL_NODE_SCRIPT_PATH,
			downloadFilename: 'install-node.sh',
			downloadLabel: 'Download script'
		},
		{
			id: 'verify',
			title: '4. Verify host readiness',
			summary:
				recipe.provider === 'tart'
					? 'Checks Apple Silicon, `tart`, APFS free space, `pmset` sleep, and host memory.'
					: 'Checks CPU virtualization, `/dev/kvm`, `libvirt`, `qemu-img`, `xorriso`, `swtpm`, OVMF, `virbr0`, `DOCKER-USER`, disk, and RAM.',
			command: recipe.verifyCommand,
			copyLabel: 'Doctor verification command',
			ariaLabel: `${recipe.label} lab-node doctor command`
		}
	];
}

/** Render a complete, self-contained Markdown setup guide for the selected distro. */
export function buildNodeSetupMarkdown(
	distroId: NodeSetupDistroId,
	options?: NodeSetupMarkdownOptions
): string {
	const recipe = getNodeSetupRecipe(distroId);
	const serverUrl = normalizeServerUrl(options?.serverUrl);
	const extractedToken = options?.joinCommand?.match(/\blabjoin_[A-Za-z0-9_-]+\b/)?.[0];
	const steps = buildNodeSetupSteps(distroId, { serverUrl, joinToken: extractedToken });
	const joinCmd =
		options?.joinCommand?.trim() ||
		(recipe.usesSudo
			? `printf '%s\\n' '<join-token>' | sudo lab-node join ${serverUrl} --token-stdin`
			: `printf '%s\\n' '<join-token>' | lab-node join ${serverUrl} --token-stdin`);

	const lines: string[] = [
		`# Testlab compute node setup — ${recipe.label}`,
		'',
		`- **Provider:** \`${recipe.provider}\` (${recipe.summary})`,
		`- **Controller:** \`${serverUrl}\``,
		''
	];

	for (const step of steps) {
		lines.push(`## ${step.title}`, '', step.summary, '', '```sh', step.command, '```', '');
	}

	lines.push(
		'## 5. Join the node',
		'',
		'Mint a single-use join token under **Admin → Nodes → Add node** and run:',
		'',
		'```sh',
		joinCmd,
		'```',
		'',
		'## Notes',
		''
	);

	for (const note of recipe.notes) {
		lines.push(`- ${note}`);
	}

	return `${lines.join('\n')}\n`;
}
