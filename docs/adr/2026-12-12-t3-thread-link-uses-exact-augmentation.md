# T3 Thread links use the exact Augmentation when no Lead names one

`session-t3-thread` used to come only from a Session Lead's T3 Origin. Leads declare agent-led Sessions, so a Thread a person created in the T3 UI never had one, and its Transcripts lost the link even though the Archive already held the exact Orchestrator Link to the same Thread.

Render now exposes `session.t3_thread`: the Lead's `machine:t3ThreadId` when present, otherwise `<Projection winner Host>:<Thread id>` from the Session's single T3 Augmentation. A Session linked from several T3 Threads stays unlinked instead of guessing. The Lead keeps precedence because it is the producer's explicit claim and its `machine` naming is what existing notes already carry.

Bundled templates render the field, so T3-linked Sessions gain one frontmatter line on their next Render. The 0.2.3 promotion goldens record this as an additional exception, alongside the Origin Host and media changes. Digests are unaffected.
