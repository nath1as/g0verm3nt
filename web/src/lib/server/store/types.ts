// The one interface all data access goes through. Implementations: SupabaseStore (production)
// and MemoryStore (tests). Times are Unix seconds in this layer; the Supabase store converts.

export type DeviceCodeStatus = 'pending' | 'approved' | 'denied';

export interface DeviceRow {
	id: string;
	user_id: string;
	name: string;
	refresh_hash: string;
	created_at: number;
	last_used_at: number | null;
	revoked_at: number | null;
}

export interface DeviceCodeRow {
	device_code_hash: string;
	user_code_hash: string;
	client_name: string;
	status: DeviceCodeStatus;
	user_id: string | null;
	created_at: number;
	expires_at: number;
	last_polled_at: number | null;
}

export interface InviteRow {
	code_hash: string;
	created_by: string;
	max_uses: number;
	uses: number;
	expires_at: number | null;
	created_at: number;
}

export interface Tenant {
	id: string;
	user_id: string;
	status: 'active' | 'suspended';
	source: 'invite' | 'subscription';
	endpoint: string | null;
	created_at: number;
}

export interface UserSummary {
	id: string;
	email: string;
	created_at: number;
}

export type RedeemOutcome = 'ok' | 'already_has_tenant' | 'invalid' | 'expired' | 'exhausted';

export interface Store {
	/** Returns false if the user_code_hash (or device_code_hash) already exists. */
	insertDeviceCode(row: Pick<DeviceCodeRow, 'device_code_hash' | 'user_code_hash' | 'client_name' | 'created_at' | 'expires_at'>): Promise<boolean>;
	getDeviceCode(deviceCodeHash: string): Promise<DeviceCodeRow | null>;
	getPendingDeviceCodeByUserHash(userCodeHash: string, now: number): Promise<DeviceCodeRow | null>;
	/** Only a pending, unexpired code changes. Returns whether it did. */
	decideDeviceCode(userCodeHash: string, userId: string, approve: boolean, now: number): Promise<boolean>;
	setDeviceCodePolled(deviceCodeHash: string, now: number): Promise<void>;
	/** Atomically delete and return an approved code, so only one poll can mint a device. */
	takeApprovedDeviceCode(deviceCodeHash: string): Promise<DeviceCodeRow | null>;
	deleteDeviceCode(deviceCodeHash: string): Promise<void>;

	insertDevice(row: DeviceRow): Promise<void>;
	getDeviceByRefreshHash(refreshHash: string): Promise<DeviceRow | null>;
	setDeviceLastUsed(id: string, now: number): Promise<void>;
	/** Non-revoked devices, newest first. */
	listDevices(userId: string): Promise<DeviceRow[]>;
	revokeDevice(userId: string, deviceId: string, now: number): Promise<boolean>;

	getTenantByUser(userId: string): Promise<Tenant | null>;
	listTenants(): Promise<Tenant[]>;
	listUsers(limit: number): Promise<UserSummary[]>;

	insertInvite(row: InviteRow): Promise<void>;
	listInvites(limit: number): Promise<InviteRow[]>;
	/** Atomic: checks the code, increments uses and creates the tenant in one step. */
	redeemInvite(userId: string, codeHash: string, now: number): Promise<{ outcome: RedeemOutcome; tenant?: Tenant }>;

	/** Increment and return the counter for (key, windowStart). */
	hitRateLimit(key: string, windowStart: number): Promise<number>;

	/** A8: write tenant_deletions (if a tenant exists), revoke devices, delete the auth user. */
	deleteAccount(userId: string, now: number): Promise<void>;

	/** Trivial query for the keep-alive trigger, plus housekeeping. */
	keepAlive(now: number): Promise<void>;
}
