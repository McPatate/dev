// Loaded into pi by pi-acp: asks the ACP client before any tool that is not
// read-only runs. pi-acp recognises the dialog by its title prefix.
const READ_ONLY = new Set(["read", "grep", "find", "ls"]);
const alwaysAllowed = new Set<string>();

export default function (pi: any) {
  pi.on("tool_call", async (event: any, ctx: any) => {
    if (READ_ONLY.has(event.toolName) || alwaysAllowed.has(event.toolName)) return undefined;
    const request = { toolCallId: event.toolCallId, toolName: event.toolName, input: event.input };
    const choice = await ctx.ui.select(
      `pi-acp:permission ${JSON.stringify(request)}`,
      ["allow_once", "allow_always", "reject_once"],
      { blockedKind: "permission" },
    );
    if (choice === "allow_always") alwaysAllowed.add(event.toolName);
    if (choice === "allow_once" || choice === "allow_always") return undefined;
    return { block: true, reason: "The user rejected this tool call." };
  });
}
