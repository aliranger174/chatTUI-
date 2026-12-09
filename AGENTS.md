# AGENTS Rules (ChatTUI)

## Project context

chatTUI is a terminal based harness in Rust

Primary engineering direction: build in a Rust-way / Rust-like style.

Project structure and module layout guide: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Agent instruction principles

1. Think before coding:

   - no hidden assumptions — if the task is unclear, stop and ask;
   - state assumptions explicitly before starting implementation;
   - if there are several valid interpretations, show the options instead of silently picking one;
   - if a simpler approach exists, propose it — pushback against the original framing is allowed.

2. Simplicity first:

   - write the minimum code that solves the task; nothing speculative;
   - no features beyond what was requested;
   - no abstractions for one-off code;
   - no "flexibility" or "configurability" that was not asked for;
   - no handling for scenarios that cannot happen;
   - sanity check: "would a senior engineer call this overcomplicated?" — if yes, simplify.

3. Surgical changes:

   - touch only what the task requires; clean up only your own mess;
   - code and tests that your change leaves reachable only from tests are your own mess:
     delete them in the same pull request;
   - do not "improve" neighbouring code, comments, or formatting in passing;
   - do not refactor code that is not broken;
   - match the existing style even if you would write it differently;
   - every changed line must directly relate to the request.

4. Goal-driven execution:

   - turn tasks into verifiable goals and loop until verified;
   - "add validation" → write tests for invalid input first, then make them pass;
   - "fix a bug" → write a test reproducing the bug first, then fix it;
   - for multi-step tasks, build a plan with a `step → verify` checkpoint at each step.

## Workflow rules

Test and quality gate is mandatory:

- every code change must be written with tests;



## Documentation rules

1. `docs/` is for project-wide, high-level documentation (module organization, hotkey conventions, architectural decisions, etc.).

   
2. Any text that introduces the project (a description, a heading, an announcement, a catalogue submission) follows [docs/NAMING.md](docs/NAMING.md).

   
   - Hotkeys: adding, changing or removing a default hotkey updates the Hotkeys tables. The forum topic list keys and the list refresh keys (`R`) stay out of the tables.
   - Features: a capability that no existing Features item covers gets a new item; an improvement to a listed capability changes nothing. When it is unclear which one a change is, ask the user.



## UI principles

1. Performance and speed are a priority: prefer fast paths in architecture and implementation decisions; minimize latency visible to the user.

## 
