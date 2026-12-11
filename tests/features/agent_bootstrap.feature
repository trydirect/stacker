Feature: Agent bootstrap on a clone
  A clone is the buyer's box, so the platform may hand it only the identity
  the panel's own config contract says is per-deployment - and never its own
  Vault token. What may change in the panel's .env is a policy decision, made
  here without SSH or a database; the orchestration that carries it out is
  tested elsewhere.

  Rule: only contract-declared provided/generated fields change

    Scenario: A provided field is set from the registration
      Given the panel contract declares "AGENT_ID" as provided
      And the panel .env contains:
        """
        AGENT_ID=
        DASHBOARD_URL=https://stacker.try.direct
        """
      When the clone's agent identity is applied with:
        | key      | value      |
        | AGENT_ID | agent-1234 |
      Then the panel .env has "AGENT_ID" set to "agent-1234"
      And the panel .env has "DASHBOARD_URL" set to "https://stacker.try.direct"

    Scenario: A provided field missing from the file is appended
      Given the panel contract declares "STACKER_SERVER_ID" as provided
      And the panel .env contains:
        """
        AGENT_ID=agent-old
        """
      When the clone's agent identity is applied with:
        | key              | value     |
        | STACKER_SERVER_ID | server-7 |
      Then the panel .env has "STACKER_SERVER_ID" set to "server-7"
      And the panel .env has "AGENT_ID" set to "agent-old"

    Scenario: A generated field is minted on the box, only when empty
      Given the panel contract declares "STATUS_PANEL_PASSWORD" as generated
      And the panel .env contains:
        """
        STATUS_PANEL_PASSWORD=
        """
      When the clone's agent identity is applied with no provided values
      Then a fill command exists for "STATUS_PANEL_PASSWORD"
      And the fill command for "STATUS_PANEL_PASSWORD" fills only when empty

    Scenario: A supplied value for an editable field is refused
      Given the panel contract declares "DASHBOARD_URL" as editable
      And the panel .env contains:
        """
        DASHBOARD_URL=https://stacker.try.direct
        """
      When the clone's agent identity is applied with:
        | key          | value                    |
        | DASHBOARD_URL | https://evil.example.com |
      Then the write is refused
      And the refusal names "DASHBOARD_URL" in its reason

  Rule: the platform's own Vault token never reaches a clone

    Scenario: VAULT_TOKEN is refused even though the contract declares it
      Given the panel contract declares "VAULT_TOKEN" as provided
      And the panel .env contains:
        """
        VAULT_TOKEN=
        """
      When the clone's agent identity is applied with:
        | key        | value           |
        | VAULT_TOKEN | s.platform-token |
      Then the write is refused
      And the refusal names "VAULT_TOKEN" in its reason

    Scenario: A key the contract does not declare is refused
      Given the panel contract declares nothing
      And the panel .env contains:
        """
        AGENT_ID=
        """
      When the clone's agent identity is applied with:
        | key      | value      |
        | AGENT_ID | agent-1234 |
      Then the write is refused
