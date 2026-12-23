// Builders for unit tests.
import type { Group } from '#lib/api/types/Group.js';
import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
import type { Job } from '#lib/api/types/Job.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { NodeCapabilities } from '#lib/api/types/NodeCapabilities.js';
import type { NodeCapacity } from '#lib/api/types/NodeCapacity.js';
import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
import type { StorageLocation } from '#lib/api/types/StorageLocation.js';
import type { User } from '#lib/api/types/User.js';
import type { UserSummary } from '#lib/api/types/UserSummary.js';

export const GIB = 1024;

export function machine(p: Partial<Machine> = {}): Machine {
	return {
		id: 'm1',
		name: 'win11-dana',
		owner_id: 'u1',
		owner_login: 'dana@example.com',
		os: 'windows',
		os_variant: 'win11-24h2',
		provider: 'libvirt',
		node_id: 'kvm-main',
		node_name: 'kvm-main',
		backend_ref: 'testlab-m1',
		state: 'running',
		resources: { vcpus: 4, memory_mib: 8 * GIB, disk_gib: 80 },
		packs: [],
		ip_address: null,
		notes: '',
		shared: false,
		visibility: 'private',
		tags: [],
		shares: [],
		can_control: true,
		imported: false,
		created_at: '2026-12-01T10:00:00Z',
		expires_at: null,
		keep_running: false,
		network_condition: { mode: 'normal' },
		network_error: null,
		last_activity_at: null,
		idle_stop_at: null,
		idle_stopped_hours: null,
		state_changed_at: '2026-12-01T10:05:00Z',
		disk_used_gib: null,
		archive: null,
		forked_from_machine_id: null,
		forked_from_machine_name: null,
		forked_from_snapshot: null,
		iso_boot: false,
		...p
	};
}

export function job(p: Partial<Job> = {}): Job {
	return {
		id: 'j1',
		kind: 'start_machine',
		state: 'running',
		machine_id: 'm1',
		user_id: 'u1',
		message: 'Starting the machine',
		progress: 0.5,
		eta_seconds: null,
		step_index: null,
		step_count: null,
		step_label: null,
		steps: [],
		error: null,
		created_at: '2026-12-08T10:00:00Z',
		updated_at: '2026-12-08T10:00:01Z',
		...p
	};
}

export function user(p: Partial<User> = {}): User {
	return {
		id: 'u1',
		login: 'dana@example.com',
		display_name: 'Dana Kim',
		role: 'member',
		quota: { max_vcpus: 16, max_memory_mib: 32 * GIB, max_disk_gib: 400, max_running: 3 },
		created_at: '2026-12-01T09:00:00Z',
		disabled: false,
		groups: [],
		...p
	};
}

export function userSummary(p: Partial<UserSummary> = {}): UserSummary {
	return {
		id: 'u1',
		login: 'dana@example.com',
		display_name: 'Dana Kim',
		role: 'member',
		...p
	};
}

export function group(p: Partial<Group> = {}): Group {
	return {
		id: 'g1',
		slug: 'qa-team',
		name: 'QA Team',
		description: 'Quality assurance engineers',
		member_count: 2,
		machine_count: 1,
		created_at: '2026-12-01T09:00:00Z',
		updated_at: '2026-12-01T09:00:00Z',
		...p
	};
}

export function capacity(p: Partial<HostCapacity> = {}): HostCapacity {
	return {
		hostname: 'labhost',
		memory_total_mib: 64 * GIB,
		memory_available_mib: 40 * GIB,
		memory_reserved_mib: 16 * GIB,
		disk_total_gib: 229,
		disk_free_gib: 98,
		cpu_threads: 24,
		storage: [],
		nodes: [],
		storage_backend: 'local_fs',
		...p
	};
}

export function nodeCapabilities(p: Partial<NodeCapabilities> = {}): NodeCapabilities {
	return {
		live_snapshots: false,
		hibernate: false,
		send_key: true,
		send_mouse: true,
		net_offline: false,
		net_isolated: false,
		net_slow_tc: false,
		flatten_disk: false,
		archive_export: false,
		domain_stats: true,
		cdrom_media: false,
		remote_update: false,
		thermal_sensors: false,
		battery_emulation: true,
		wifi_passthrough: false,
		...p
	};
}

export function nodeCapacity(p: Partial<NodeCapacity> = {}): NodeCapacity {
	return {
		hostname: 'macbook-pro.local',
		memory_total_mib: 48 * GIB,
		memory_available_mib: 36 * GIB,
		memory_reserved_mib: 16 * GIB,
		disk_total_gib: 1000,
		disk_free_gib: 420,
		cpu_threads: 14,
		max_vms: 1,
		running_vms: 0,
		cached_images: ['ghcr.io/cirruslabs/macos-tahoe-base:latest'],
		...p
	};
}

export function node(p: Partial<NodeInfo> = {}): NodeInfo {
	return {
		id: 'mac-node',
		name: 'MacBook Pro',
		provider: 'tart',
		arch: 'aarch64',
		supported_os: ['mac_os'],
		status: 'online',
		draining: false,
		schedulable: true,
		memory_reserve_mib: 16 * GIB,
		max_vms: 1,
		labels: [],
		capabilities: nodeCapabilities(),
		version: '0.1.0',
		version_status: 'up_to_date',
		last_seen_at: '2026-12-08T10:00:00Z',
		capacity: nodeCapacity(),
		update_policy: 'inherit',
		...p
	};
}

export function storage(p: Partial<StorageLocation> = {}): StorageLocation {
	return {
		kind: 'data',
		path: '/srv/testlab',
		available: true,
		reason: null,
		hint: null,
		total_bytes: 1000 * 1024 ** 3,
		free_bytes: 400 * 1024 ** 3,
		required_mount: null,
		mount_point: '/',
		device: 'nvme0n1p2',
		rotational: false,
		usb: false,
		same_disk_as: [],
		...p
	};
}

/** An archived machine (as labd lists it after `POST /archive`). */
export function archived(p: Partial<Machine> = {}): Machine {
	return machine({
		id: 'm2',
		name: 'win10-old',
		state: 'archived',
		disk_used_gib: null,
		archive: {
			path: '/mnt/labstore/archive/machines/win10-old-m2-20261201-100000',
			size_bytes: 12 * 1024 ** 3,
			archived_at: '2026-12-01T10:00:00Z',
			snapshots: ['clean']
		},
		...p
	});
}
