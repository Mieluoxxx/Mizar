export default {
  tools: [
    {
      name: "example_hello",
      description: "Return a greeting message.",
      parameters: {
        type: "object",
        properties: {
          name: { type: "string", description: "Name to greet" }
        },
        required: ["name"]
      },
      async run(args, ctx) {
        return `Hello, ${args.name}! (from ${ctx.plugin.id})`;
      }
    }
  ],
  events: {
    "tools/pre-execute": async (_ev, _ctx) => null
  }
};
