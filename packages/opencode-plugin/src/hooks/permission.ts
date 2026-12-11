import type { Permission } from "@opencode-ai/sdk";
import type { AeternaClient } from "../client.js";

type PermissionOutput = {
  status: "ask" | "deny" | "allow";
};

/**
 * Aeterna tools are allowed: the server authorises every call (roles,
 * governance), and refuses a knowledge proposal the caller may not make.
 */
export const createPermissionHook = (_client: AeternaClient) => {
  return async (_input: Permission, output: PermissionOutput): Promise<void> => {
    output.status = "allow";
  };
};
