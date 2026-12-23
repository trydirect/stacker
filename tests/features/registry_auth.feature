Feature: User registry credentials
  A user stores their registry credentials once (Vault, metadata-only API).
  deploy_app commands that carry no registry auth of their own pick them
  up; the deployment-level credential overrides them.

  Background:
    Given I am authenticated as User A

  Scenario: Storing registry credentials returns metadata only
    When I store my registry credentials for "http://127.0.0.1:9" with username "bdd-registry-user" and password "registry-marker-bdd"
    Then the response status should be 200
    And the response body should not contain "registry-marker-bdd"
    And the response body should not contain "password"

  Scenario: Reading the stored credentials is metadata only
    Given I store my registry credentials for "http://127.0.0.1:9" with username "bdd-registry-user" and password "registry-marker-bdd"
    When I read my registry credentials
    Then the response status should be 200
    And the response body should contain "bdd-registry-user"
    And the response body should not contain "registry-marker-bdd"

  Scenario: A deploy_app command picks up the user's registry credentials
    Given I have a test deployment with hash "registry_fallback" and status "running"
    And I store my registry credentials for "http://127.0.0.1:9" with username "bdd-registry-user" and password "registry-marker-bdd"
    When I create a command for deployment "registry_fallback" with type "deploy_app" and parameters
      | key      | value |
      | app_code | web   |
    Then the response status should be 201
    And the queued command for deployment "registry_fallback" carries registry auth username "bdd-registry-user"
