---
name: pr-ready
description: Mark a draft PR as ready for review after validating it's in a good state
argument-hint: "[preserve] [reviewer name(s)]"
---

# PR Ready

Mark a draft PR as ready for human review. This validates the PR is in a good state before transitioning it out of draft mode.

## Instructions

If the user mentioned one or more people's names as reviewers, use GitHub search (e.g., `gh api "search/users?q=FULLNAME+in:name"` or check the repo's contributors via `gh api repos/OWNER/REPO/contributors`) to determine their GitHub usernames. Tell the user who you've resolved the names to (e.g., "I'll request reviews from @alice (Alice Smith) and @bob (Bob Jones)") before proceeding. Then pass `--reviewer <username>` for each reviewer to `pr-loop ready` (e.g., `--reviewer alice --reviewer bob`).

Run `pr-loop ready` (add `--preserve-claude-threads` if user passed "preserve", add `--reviewer <username>` if a reviewer was identified, add `--expected-commits N` if the user specified an expected commit count):

1. Verify the PR is currently in draft mode
2. Verify the PR has exactly one commit (or `--expected-commits N` commits if specified). If not, follow the squash instructions in the output, force-push, then run `pr-loop --wait-until-actionable-or-happy --maintain-status` to wait for CI, and finally run `pr-loop ready` again
3. Validate that:
   - All CI checks are passing (no failures or pending)
   - All review threads are resolved (not just responded to)
4. Delete resolved "pure-Claude" review threads: threads where every comment is from Claude or from the user driving the loop, with nobody else involved (unless `--preserve-claude-threads` is passed)
5. Remove the LLM iteration status block from the PR description
6. Mark the PR as ready for review (non-draft)

## When to Use

Use this skill when:
- You've finished iterating on a PR with `/pr-loop` or `/pr-loop-unattended`
- The PR is in a good state (CI green, all threads resolved)
- The PR has been squashed to a single commit
- You're ready for human reviewers to look at it

## Example

```
pr-loop ready
```

Output on success:
```
Checking PR draft status...
✓ PR is in draft mode
Checking PR commit count...
✓ PR has a single commit
Validating PR state...
✓ All threads resolved
✓ All CI checks passed
Removing status block from PR description...
✓ Status block removed
Marking PR as ready for review...
✓ PR marked as ready for review

🎉 PR is now ready for human review!
```

## Preserving Pure-Claude Threads (Optional)

When iterating with an LLM, you end up with review threads that are just a conversation between the user and Claude (the user's review comments, Claude's replies, Claude talking to itself during iterations). These are "pure-Claude" threads: not a real collaboration with another person. They are typically noise for human reviewers, so by default they are deleted, including the user's own comments in them.

**If the user specifically requests preservation** (e.g., `/pr-ready preserve`), pass `--preserve-claude-threads` to keep these threads.

By default, all comments in resolved pure-Claude threads are deleted, the user's included. Threads with a comment from anyone other than the user or Claude are always preserved.

## If Squashing Is Needed

If `pr-loop ready` fails because the PR has multiple commits, follow the squash instructions in the output, then:

1. Force-push the squashed branch: `git push --force-with-lease`
2. Wait for CI by running exactly: `pr-loop --wait-until-actionable-or-happy --maintain-status`
3. Once that exits successfully (meaning CI passed), run `pr-loop ready` again

**CRITICAL**: You MUST use `--wait-until-actionable-or-happy` (NOT `--wait-until-actionable`). The `--wait-until-actionable` flag will NOT exit when CI passes — it only exits when there are comments or failures to address. The `-or-happy` variant is what exits successfully when CI is green with no comments.

## If CI Is Still Pending

If `pr-loop ready` fails because CI checks are still pending, wait for CI by running exactly:

```
pr-loop --wait-until-actionable-or-happy --maintain-status
```

Once that exits successfully, run `pr-loop ready` again.

**CRITICAL**: Use `--wait-until-actionable-or-happy` (NOT `--wait-until-actionable`). Only the `-or-happy` variant exits successfully when CI passes with no comments. Do NOT use `sleep` to wait for CI either.

## Important Notes

- **If pr-loop is running as a background task**, stop it first before running `pr-loop ready`.
- The PR must be in draft mode - this command is for transitioning drafts to ready
- The PR must have exactly one commit (or the number specified via `--expected-commits`) - squash your commits before running
- CI must be fully passing (not pending) before marking ready
- All review threads must be actually resolved (having Claude's response as the last comment is not enough)
