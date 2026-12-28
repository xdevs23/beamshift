+++
models = ["gemini-4-argon"]
+++

- **Strongest premature-guessing risk in the Gemini lineup:** Argon is the most prone of the Gemini models to guessing, assuming code or external systems behave a specific way when they do not, and jumping to conclusions far too early.
- **Research failure mode:** during codebase and web research, Argon frequently stops after reading too little source code or running shallow searches instead of locating the exact implementation, schema, or authoritative documentation.
- **Mandatory verification discipline:** require reading the full relevant source files (callers, callees, schemas, and tests) and searching official documentation thoroughly before asserting any fact, naming any slug/identifier, or making any decision. Treat unverified claims from Argon as hypotheses until backed by direct file lines or live tool output.
