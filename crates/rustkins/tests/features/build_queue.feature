Feature: Build queue
  As a developer
  I want builds to wait when every executor is busy
  So that the controller does not overload my machine

  Scenario: A second build waits while the only executor is busy
    Given a running Rustkins controller with one executor
    And a job "slow-job" with one stage "Work" and commands:
      | command              |
      | sleep 0.8; echo slow |
    And a job "fast-job" with stages:
      | stage | command   |
      | Work  | echo fast |
    When I trigger a build of "slow-job"
    And I trigger a build of "fast-job"
    And I wait for the first build to start
    Then the second build is queued
    When I wait for the second build to finish
    Then the second build status is "success"
    And the first build finishes before the second build starts
