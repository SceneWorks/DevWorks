-- Cut over direct Claude subscription connections to historical records.
-- Keep account and credential ownership, model IDs, pins, transcripts and usage intact.
UPDATE router_connections
   SET enabled = 0
 WHERE profile = 'ClaudeSubscriptionMessages' AND enabled = 1;
