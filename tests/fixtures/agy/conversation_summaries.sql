-- Synthetic agy 1.5.x `conversation_summaries.db` for the fixture Store.
-- Tests build the database from this file; no binary fixture is committed.
CREATE TABLE `conversation_summaries` (`conversation_id` text,`title` text NOT NULL DEFAULT "",`preview` text NOT NULL DEFAULT "",`step_count` integer NOT NULL DEFAULT 0,`last_modified_time` datetime NOT NULL,`workspace_uris` text NOT NULL,`status` text NOT NULL DEFAULT "",`source` text NOT NULL DEFAULT "",`project_id` text NOT NULL DEFAULT "",`agent_name` text NOT NULL DEFAULT "",`parent_conversation_id` text NOT NULL DEFAULT "",`nesting_depth` integer NOT NULL DEFAULT 0,`battle_id` text NOT NULL DEFAULT "",`winning_conversation_id` text NOT NULL DEFAULT "",`not_fully_idle` numeric NOT NULL DEFAULT false,`killed` numeric NOT NULL DEFAULT false,`last_user_input_time` datetime NOT NULL,`last_user_input_step_index` integer NOT NULL DEFAULT -1,`app_data_dir` text NOT NULL DEFAULT "",`raw_summary` blob,`group_id` text NOT NULL DEFAULT "",PRIMARY KEY (`conversation_id`));
CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL) WITHOUT ROWID;
INSERT INTO conversation_summaries VALUES
  ('f34eee34-3d0d-4c5f-8e39-cd4bf7170e55','','Turn 1. Run the shell command ''seq 1 400''',14,'2026-12-10 09:03:43.234713+00:00','["file:///tmp/agy-smoke"]','CASCADE_RUN_STATUS_IDLE','','default-cli-project','','',0,'','',0,0,'2026-12-10 09:03:27.436281+00:00',7,'antigravity-cli',X'0a0973796e746865746963','');
INSERT INTO conversation_summaries VALUES
  ('0549afbe-b609-4d5d-b482-8070647c09cb','','',6,'2026-12-10 09:03:41.53318+00:00','["file:///tmp/agy-smoke"]','CASCADE_RUN_STATUS_IDLE','','default-cli-project','research','f34eee34-3d0d-4c5f-8e39-cd4bf7170e55',1,'','',0,0,'0001-01-01 00:00:00+00:00',-1,'antigravity-cli',X'0a0973796e746865746963','');
-- An Antigravity IDE conversation: summarized here, transcript elsewhere.
INSERT INTO conversation_summaries VALUES
  ('c0ffee00-0000-4000-8000-000000000001','Example IDE chat','',3,'2026-05-01 12:00:00+00:00','["file:///workspace/ide-project"]','CASCADE_RUN_STATUS_IDLE','','','','',0,'','',0,0,'2026-05-01 12:00:00+00:00',0,'antigravity',NULL,'');
INSERT INTO conversation_parents VALUES ('0549afbe-b609-4d5d-b482-8070647c09cb','f34eee34-3d0d-4c5f-8e39-cd4bf7170e55');
