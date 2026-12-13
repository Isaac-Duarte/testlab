// Typed API client for project/team Groups and group memberships.
import { request } from './client.js';
import type { AddGroupMemberRequest } from './types/AddGroupMemberRequest.js';
import type { CreateGroupRequest } from './types/CreateGroupRequest.js';
import type { Group } from './types/Group.js';
import type { GroupMember } from './types/GroupMember.js';
import type { UpdateGroupMemberRequest } from './types/UpdateGroupMemberRequest.js';
import type { UpdateGroupRequest } from './types/UpdateGroupRequest.js';

const enc = encodeURIComponent;

export const groupsApi = {
	list: (signal?: AbortSignal) => request<Group[]>('GET', '/groups', undefined, signal),
	get: (id: string, signal?: AbortSignal) =>
		request<Group>('GET', `/groups/${enc(id)}`, undefined, signal),
	create: (req: CreateGroupRequest) => request<Group, CreateGroupRequest>('POST', '/groups', req),
	update: (id: string, req: UpdateGroupRequest) =>
		request<Group, UpdateGroupRequest>('PATCH', `/groups/${enc(id)}`, req),
	delete: (id: string) => request<void>('DELETE', `/groups/${enc(id)}`),

	members: (groupId: string, signal?: AbortSignal) =>
		request<GroupMember[]>('GET', `/groups/${enc(groupId)}/members`, undefined, signal),
	addMember: (groupId: string, req: AddGroupMemberRequest) =>
		request<GroupMember, AddGroupMemberRequest>('POST', `/groups/${enc(groupId)}/members`, req),
	updateMember: (groupId: string, userId: string, req: UpdateGroupMemberRequest) =>
		request<GroupMember, UpdateGroupMemberRequest>(
			'PATCH',
			`/groups/${enc(groupId)}/members/${enc(userId)}`,
			req
		),
	removeMember: (groupId: string, userId: string) =>
		request<void>('DELETE', `/groups/${enc(groupId)}/members/${enc(userId)}`)
};
