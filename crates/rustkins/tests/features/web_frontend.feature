Feature: Web frontend and API proxy
  As a developer
  I want to open the Rustkins web frontend through one port
  So that I can use the dashboard remotely while it proxies API calls

  Scenario: The web frontend serves the dashboard
    Given a running Rustkins controller with a web frontend
    When I open the web frontend home page
    Then the response status is 200
    And the page contains "Rustkins"

  Scenario: API calls through the web frontend reach the controller
    Given a running Rustkins controller with a web frontend
    And a job "web-job" with one stage "Build" and commands:
      | command             |
      | echo from-web-proxy |
    When I trigger a build of "web-job" through the web frontend
    And I wait for the build to finish through the web frontend
    Then the build status is "success"
    And the build log contains "from-web-proxy"

  Scenario: The web frontend reports API errors
    Given a running Rustkins controller with a web frontend
    When I request the job "missing" through the web frontend
    Then the response status is 404
    And the error message mentions "not found"
