/** How each AI tool is connected to Devluma's MCP server (ADR 0034). */
export interface McpClient {
  id: string;
  name: string;
  /** What to do with the generated text. */
  instructions: string;
  /** "Prompt", or "Configuration" for a tool that can't set itself up. */
  output: "prompt" | "configuration";
  generate: (cli: string) => string;
  manual: { title: string; steps: string; text: (cli: string) => string };
}

const json = (value: unknown) => JSON.stringify(value, null, 2);
const mcpServers = (cli: string) => json({ mcpServers: { devluma: { command: cli, args: ["mcp"] } } });

const INTRO = "Connect Devluma, the app that runs my local development sites, to this tool as an MCP server.";
const OUTRO =
  "Don't change anything else. Then tell me how to load the new server, and check the connection with Devluma's `status` tool.";

export const MCP_CLIENTS: McpClient[] = [
  {
    id: "claude-code",
    name: "Claude Code",
    instructions: "Paste this prompt into Claude Code. It adds Devluma for all your projects.",
    output: "prompt",
    generate: (cli) =>
      `${INTRO}\n\nRun this command:\n\nclaude mcp add --scope user devluma -- "${cli}" mcp\n\n${OUTRO}`,
    manual: {
      title: "Command",
      steps: "Run this in a terminal, then start a new Claude Code session.",
      text: (cli) => `claude mcp add --scope user devluma -- "${cli}" mcp`,
    },
  },
  {
    id: "claude-desktop",
    name: "Claude Desktop",
    instructions:
      "Claude Desktop can't add a server from a prompt. Open Settings, then Developer, then Edit Config, and add this to the file. Restart Claude Desktop afterwards.",
    output: "configuration",
    generate: mcpServers,
    manual: {
      title: "claude_desktop_config.json",
      steps: "The file is in %APPDATA%\\Claude. Keep servers that are in it already.",
      text: mcpServers,
    },
  },
  {
    id: "codex",
    name: "Codex",
    instructions: "Paste this prompt into Codex. It adds Devluma for all your projects.",
    output: "prompt",
    generate: (cli) => `${INTRO}\n\nRun this command:\n\ncodex mcp add devluma -- "${cli}" mcp\n\n${OUTRO}`,
    manual: {
      title: "config.toml",
      steps: "Add this to config.toml in the .codex folder of your user folder.",
      text: (cli) => `[mcp_servers.devluma]\ncommand = '${cli}'\nargs = ["mcp"]`,
    },
  },
  {
    id: "cursor",
    name: "Cursor",
    instructions: "Paste this prompt into Cursor's agent. It adds Devluma for all your projects.",
    output: "prompt",
    generate: (cli) =>
      `${INTRO}\n\nAdd this to .cursor/mcp.json in my user folder. Create the file if it's missing, and keep the servers that are in it:\n\n${mcpServers(cli)}\n\n${OUTRO}`,
    manual: {
      title: "mcp.json",
      steps: "Add this to .cursor\\mcp.json in your user folder, or in one project's folder.",
      text: mcpServers,
    },
  },
  {
    id: "other",
    name: "Other",
    instructions: "Paste this prompt into any AI agent that can use local MCP servers.",
    output: "prompt",
    generate: (cli) =>
      `${INTRO}\n\nAdd a local (stdio) MCP server named "devluma" to your own configuration, and keep the servers that are in it:\n\nCommand: ${cli}\nArguments: mcp\n\n${OUTRO}`,
    manual: {
      title: "Configuration",
      steps: "Most tools read this form. Some use another name than mcpServers; see the tool's own help.",
      text: mcpServers,
    },
  },
];
