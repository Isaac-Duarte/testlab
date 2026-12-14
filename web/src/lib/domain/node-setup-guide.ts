// Verified host setup recipes for preparing Linux KVM (`libvirt`) and macOS (`tart`) worker nodes.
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
	let last = 0;
	for (const match of input.matchAll(/`([^`]+)`/g)) {
		if (match.index > last) out.push({ code: false, text: input.slice(last, match.index) });
		if (match[1] !== undefined) out.push({ code: true, text: match[1] });
		last = match.index + match[0].length;
	}
	if (last < input.length) out.push({ code: false, text: input.slice(last) });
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
const LINUX_RELOGIN_NOTE =
	'Re-login (or run `newgrp libvirt`) after `usermod` if running `lab-node doctor` without `sudo`.';

function linuxRecipe(
	id: Exclude<NodeSetupDistroId, 'macos'>,
	label: string,
	packageManager: Exclude<NodePackageManager, 'brew'>,
	summary: string,
	packagesSummary: string,
	packagesCommand: string,
	notes: readonly string[]
): NodeSetupRecipe {
	return {
		id,
		label,
		provider: 'libvirt',
		packageManager,
		summary,
		usesSudo: true,
		packagesSummary,
		packagesCommand,
		postInstallTitle: 'Enable libvirt, virbr0, and groups',
		postInstallSummary:
			'Starts `libvirtd`, enables the `default` NAT bridge (`virbr0`), and grants `kvm`/`libvirt` access.',
		postInstallCommand: LINUX_HOST_SETUP_CMD,
		verifyCommand: 'sudo lab-node doctor',
		notes
	};
}

const RECIPE_BY_ID: Record<NodeSetupDistroId, NodeSetupRecipe> = {
	'ubuntu-debian': linuxRecipe(
		'ubuntu-debian',
		'Ubuntu / Debian',
		'apt',
		'Linux KVM · apt (x86_64)',
		'KVM/libvirt, `qemu-img` (`qemu-utils`), UEFI Secure Boot (`ovmf`), virtual TPM 2.0 (`swtpm`), seed ISO builder (`xorriso`), traffic shaping (`iproute2`), and `minisign`.',
		'sudo apt-get update && sudo apt-get install -y \\\n  qemu-system-x86 libvirt-daemon-system libvirt-clients \\\n  qemu-utils ovmf swtpm swtpm-tools xorriso iproute2 minisign curl',
		[
			LINUX_HARDWARE_NOTE,
			LINUX_DOCKER_NOTE,
			`${LINUX_RELOGIN_NOTE} \`lab-node join\` runs as root and creates the dedicated \`lab-node\` service user.`
		]
	),
	'fedora-rhel': linuxRecipe(
		'fedora-rhel',
		'Fedora / RHEL',
		'dnf',
		'Linux KVM · dnf (Fedora, RHEL, Rocky)',
		'KVM/libvirt, `qemu-img`, UEFI Secure Boot (`edk2-ovmf`), virtual TPM 2.0 (`swtpm`), seed ISO builder (`xorriso`), traffic shaping (`iproute`), and `minisign`.',
		'sudo dnf install -y \\\n  qemu-kvm libvirt qemu-img edk2-ovmf \\\n  swtpm swtpm-tools xorriso iproute minisign curl',
		[
			'On RHEL, Rocky, or AlmaLinux, enable EPEL first if `minisign` is not in base repos (`sudo dnf install -y epel-release`).',
			LINUX_DOCKER_NOTE,
			LINUX_HARDWARE_NOTE
		]
	),
	arch: linuxRecipe(
		'arch',
		'Arch Linux',
		'pacman',
		'Linux KVM · pacman',
		'KVM/libvirt (`qemu-base`, `libvirt`, `dnsmasq`), `qemu-img`, UEFI Secure Boot (`edk2-ovmf`), virtual TPM 2.0 (`swtpm`), `xorriso`, `iproute2`, and `minisign`.',
		'sudo pacman -S --needed \\\n  qemu-base libvirt dnsmasq qemu-img edk2-ovmf \\\n  swtpm xorriso iproute2 minisign curl',
		[
			'Arch’s `edk2-ovmf` ships an empty Secure Boot NVRAM template; `lab-node` enrolls Microsoft UEFI keys automatically on first Windows 11 boot.',
			LINUX_DOCKER_NOTE,
			LINUX_RELOGIN_NOTE
		]
	),
	opensuse: linuxRecipe(
		'opensuse',
		'openSUSE',
		'zypper',
		'Linux KVM · zypper (Tumbleweed / Leap)',
		'KVM/libvirt, `qemu-img` (`qemu-tools`), UEFI Secure Boot (`qemu-ovmf-x86_64`), virtual TPM 2.0 (`swtpm`), `xorriso`, `dnsmasq`, `iproute2`, and `minisign`.',
		'sudo zypper install -y \\\n  qemu-kvm libvirt libvirt-daemon-qemu libvirt-client \\\n  qemu-tools qemu-ovmf-x86_64 swtpm xorriso dnsmasq iproute2 minisign curl',
		[LINUX_HARDWARE_NOTE, LINUX_DOCKER_NOTE, LINUX_RELOGIN_NOTE]
	),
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
		postInstallCommand:
			'sudo pmset -c sleep 0\ntart pull ghcr.io/cirruslabs/macos-tahoe-base:latest',
		verifyCommand: 'lab-node doctor',
		notes: [
			'Requires Apple Silicon (M1 or newer) running macOS 15+ on an APFS volume with 100+ GB free (32–48 GB unified memory recommended).',
			'Run `lab-node join` without `sudo` so the LaunchAgent runs in your user GUI session with access to `~/.tart` and Apple `Virtualization.framework`.',
			'Apple caps concurrent macOS VMs at 2 per host (`max_vms` defaults to `1` and clamps to `1..=2`).'
		]
	}
};

export const NODE_SETUP_RECIPES: readonly NodeSetupRecipe[] = (
	['ubuntu-debian', 'fedora-rhel', 'arch', 'opensuse', 'macos'] as const
).map((id) => RECIPE_BY_ID[id]);

export const NODE_SETUP_DISTRO_OPTIONS = NODE_SETUP_RECIPES.map((r) => ({
	value: r.id,
	label: r.label
}));

export const getNodeSetupRecipe = (distroId: NodeSetupDistroId): NodeSetupRecipe =>
	RECIPE_BY_ID[distroId];

export function defaultDistroForProvider(
	provider: '' | NodeSetupProvider,
	current?: NodeSetupDistroId
): NodeSetupDistroId {
	if (provider === 'tart') return 'macos';
	if (provider === 'libvirt') {
		return current && RECIPE_BY_ID[current].provider === 'libvirt' ? current : 'ubuntu-debian';
	}
	return current ?? 'ubuntu-debian';
}

const normalizeServerUrl = (serverUrl?: string): string =>
	serverUrl?.trim().replace(/\/+$/, '') || DEFAULT_SERVER_URL;

export function buildInstallBinaryCommand(
	distroId: NodeSetupDistroId,
	serverUrl?: string,
	joinToken?: string
): string {
	const recipe = RECIPE_BY_ID[distroId];
	const url = normalizeServerUrl(serverUrl);
	const token = joinToken?.trim() || '<join-token>';
	const runLine = recipe.usesSudo
		? `  printf '%s\\n' '${token}' | sudo ./install-node.sh --server-url ${url} --token-stdin`
		: `  printf '%s\\n' '${token}' | ./install-node.sh --install-dir /opt/homebrew/bin --server-url ${url} --token-stdin`;
	return `curl -fsSL ${url}${INSTALL_NODE_SCRIPT_PATH} -o install-node.sh && \\\n  chmod +x install-node.sh && \\\n${runLine}`;
}

export function buildNodeSetupSteps(
	distroId: NodeSetupDistroId,
	options?: { serverUrl?: string; joinToken?: string }
): NodeSetupStep[] {
	const r = RECIPE_BY_ID[distroId];
	const isTart = r.provider === 'tart';
	const binPath = isTart ? '/opt/homebrew/bin/lab-node' : '/usr/local/bin/lab-node';
	return [
		{
			id: 'packages',
			title: '1. Install packages',
			summary: r.packagesSummary,
			command: r.packagesCommand,
			copyLabel: `${r.label} package install command`,
			ariaLabel: `${r.label} package install command`
		},
		{
			id: 'host-setup',
			title: `2. ${r.postInstallTitle}`,
			summary: r.postInstallSummary,
			command: r.postInstallCommand,
			copyLabel: `${r.label} host setup commands`,
			ariaLabel: `${r.label} host setup commands`
		},
		{
			id: 'install',
			title: '3. Install signed lab-node binary',
			summary: `Downloads \`install-node.sh\` and the signed \`lab-node\` binary from this controller (authenticated with your join token), verifies the \`.minisig\` Ed25519 signature via \`minisign\`, and installs \`${binPath}\`.`,
			command: buildInstallBinaryCommand(distroId, options?.serverUrl, options?.joinToken),
			copyLabel: `${r.label} binary install command`,
			ariaLabel: `${r.label} binary install command`,
			downloadHref: INSTALL_NODE_SCRIPT_PATH,
			downloadFilename: 'install-node.sh',
			downloadLabel: 'Download script'
		},
		{
			id: 'verify',
			title: '4. Verify host readiness',
			summary: isTart
				? 'Checks Apple Silicon, `tart`, APFS free space, `pmset` sleep, and host memory.'
				: 'Checks CPU virtualization, `/dev/kvm`, `libvirt`, `qemu-img`, `xorriso`, `swtpm`, OVMF, `virbr0`, `DOCKER-USER`, disk, and RAM.',
			command: r.verifyCommand,
			copyLabel: 'Doctor verification command',
			ariaLabel: `${r.label} lab-node doctor command`
		}
	];
}

export function buildNodeSetupMarkdown(
	distroId: NodeSetupDistroId,
	options?: NodeSetupMarkdownOptions
): string {
	const r = RECIPE_BY_ID[distroId];
	const serverUrl = normalizeServerUrl(options?.serverUrl);
	const joinToken = options?.joinCommand?.match(/\blabjoin_[A-Za-z0-9_-]+\b/)?.[0];
	const steps = buildNodeSetupSteps(distroId, { serverUrl, joinToken });
	const joinCmd =
		options?.joinCommand?.trim() ||
		`printf '%s\\n' '<join-token>' | ${r.usesSudo ? 'sudo ' : ''}lab-node join ${serverUrl} --token-stdin`;
	return (
		[
			`# Testlab compute node setup — ${r.label}`,
			'',
			`- **Provider:** \`${r.provider}\` (${r.summary})`,
			`- **Controller:** \`${serverUrl}\``,
			'',
			...steps.flatMap((s) => [`## ${s.title}`, '', s.summary, '', '```sh', s.command, '```', '']),
			'## 5. Join the node',
			'',
			'Mint a single-use join token under **Admin → Nodes → Add node** and run:',
			'',
			'```sh',
			joinCmd,
			'```',
			'',
			'## Notes',
			'',
			...r.notes.map((n) => `- ${n}`)
		].join('\n') + '\n'
	);
}
