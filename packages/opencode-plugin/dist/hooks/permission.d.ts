import type { Permission } from "@opencode-ai/sdk";
import type { AeternaClient } from "../client.js";
type PermissionOutput = {
    status: "ask" | "deny" | "allow";
};
/**
 * Aeterna tools are allowed: the server authorises every call (roles,
 * governance), and refuses a knowledge proposal the caller may not make.
 */
export declare const createPermissionHook: (_client: AeternaClient) => (_input: Permission, output: PermissionOutput) => Promise<void>;
export {};
//# sourceMappingURL=permission.d.ts.map