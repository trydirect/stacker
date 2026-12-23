Feature: Health Check
  The health check endpoint verifies that the Stacker server is running
  and returns only the overall status.

  Scenario: Server responds to health check with status report
    When I send a GET request to "/health_check"
    Then the response status should be one of "200, 503"
    And the response JSON should have key "status"

