/**
 * Aeterna tools are allowed: the server authorises every call (roles,
 * governance), and refuses a knowledge proposal the caller may not make.
 */
export const createPermissionHook = (_client) => {
    return async (_input, output) => {
        output.status = "allow";
    };
};
//# sourceMappingURL=permission.js.map