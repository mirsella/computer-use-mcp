import { Plugin, Skill } from "@opencode/plugin";
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { parse } from "yaml";

const launcher = fileURLToPath(new URL("../host/mcp-server", import.meta.url));
const path = fileURLToPath(new URL("../skills/computer-use-mcp/SKILL.md", import.meta.url));

export default Plugin.define({
  id: "@mirsella/computer-use-mcp",
  async setup(ctx) {
    const { enabled = true } = ctx.options;
    if (typeof enabled !== "boolean") throw new Error("enabled must be a boolean");
    let existingServer;
    await ctx.mcp.transform(editor => {
      existingServer = editor.get("computer_use");
      if (existingServer) return;
      editor.set("computer_use", {
        type: "local", command: ["bash", launcher, "mcp"],
        // The agent has to look at each screenshot before it acts, so scripting calls gains nothing.
        disabled: !enabled, codemode: false,
        timeout: { startup: 30_000, catalog: 30_000, execution: 150_000 },
      });
    });
    if (existingServer ? existingServer.disabled : !enabled) return;
    const text = await readFile(path, "utf8");
    const frontmatter = text.match(/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/);
    if (!frontmatter) throw new Error(`Missing skill frontmatter: ${path}`);
    const meta = parse(frontmatter[1]);
    if (!meta || typeof meta.name !== "string" || typeof meta.description !== "string") throw new Error(`Invalid skill metadata: ${path}`);
    const skill = Skill.Info.make({ id: Skill.ID.make(meta.name), name: Skill.Name.make(meta.name), description: meta.description,
      path: Skill.Info.fields.path.make(path), content: text.slice(frontmatter[0].length) });
    await ctx.skill.transform(editor => editor.add(skill));
  },
});
