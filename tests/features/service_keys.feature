Feature: Service keys are never served by config tools
  Config tools must not expose service keys: registry credentials
  (`_registry_auth`), per-app env bodies (`*_env`) and config bundles
  (`*_configs`). `get_vault_config` serves named config files only;
  `get_docker_compose_yaml` serves compose only.

  Background:
    Given I am authenticated as User A

  Scenario: get_vault_config refuses the registry auth key
    Given I have a test deployment with hash "guard_reg" and status "running"
    And the deployment "guard_reg" has a stored registry auth config with password "reg-secret-bdd"
    When I connect to the MCP WebSocket endpoint
    And I send an MCP initialize request
    And I send an MCP tools/call request for "get_vault_config" with arguments:
      """
      {"deployment_hash": "guard_reg", "app_code": "_registry_auth"}
      """
    Then the MCP tool response should be an error
    And the MCP tool text response should contain "service key"
    And the MCP tool text response should not contain "reg-secret-bdd"

  Scenario: get_vault_config refuses the app env config key
    Given I have a test deployment with hash "guard_env" and status "running"
    And the deployment "guard_env" has a stored "web_env" config with content "env-body-marker-bdd"
    When I connect to the MCP WebSocket endpoint
    And I send an MCP initialize request
    And I send an MCP tools/call request for "get_vault_config" with arguments:
      """
      {"deployment_hash": "guard_env", "app_code": "web_env"}
      """
    Then the MCP tool response should be an error
    And the MCP tool text response should contain "service key"
    And the MCP tool text response should not contain "env-body-marker-bdd"

  Scenario: get_vault_config still serves a named config file
    Given I have a test deployment with hash "guard_plain" and status "running"
    And the deployment "guard_plain" has a stored "nginx.conf" config with content "server_name example.test;"
    When I connect to the MCP WebSocket endpoint
    And I send an MCP initialize request
    And I send an MCP tools/call request for "get_vault_config" with arguments:
      """
      {"deployment_hash": "guard_plain", "app_code": "nginx.conf"}
      """
    Then the MCP tool response should not be an error

  Scenario: get_docker_compose_yaml refuses the registry auth key
    Given I have a test deployment with hash "guard_reg2" and status "running"
    And the deployment "guard_reg2" has a stored registry auth config with password "reg-secret-bdd-2"
    When I connect to the MCP WebSocket endpoint
    And I send an MCP initialize request
    And I send an MCP tools/call request for "get_docker_compose_yaml" with arguments:
      """
      {"deployment_hash": "guard_reg2", "app_code": "_registry_auth"}
      """
    Then the MCP tool response should be an error
    And the MCP tool text response should contain "service key"
    And the MCP tool text response should not contain "reg-secret-bdd-2"

  Scenario: get_docker_compose_yaml refuses the app env config key
    Given I have a test deployment with hash "guard_env2" and status "running"
    And the deployment "guard_env2" has a stored "web_env" config with content "env-body-marker-bdd-2"
    When I connect to the MCP WebSocket endpoint
    And I send an MCP initialize request
    And I send an MCP tools/call request for "get_docker_compose_yaml" with arguments:
      """
      {"deployment_hash": "guard_env2", "app_code": "web_env"}
      """
    Then the MCP tool response should be an error
    And the MCP tool text response should contain "service key"
    And the MCP tool text response should not contain "env-body-marker-bdd-2"

  Scenario: get_docker_compose_yaml still serves the compose
    Given I have a test deployment with hash "guard_compose" and status "running"
    And the deployment "guard_compose" has a stored "_compose" config with content "services: {}"
    When I connect to the MCP WebSocket endpoint
    And I send an MCP initialize request
    And I send an MCP tools/call request for "get_docker_compose_yaml" with arguments:
      """
      {"deployment_hash": "guard_compose"}
      """
    Then the MCP tool response should not be an error
