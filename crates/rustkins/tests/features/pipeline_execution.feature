Feature: Pipeline execution
  As a developer
  I want Rustkins to run my stages and capture a console log
  So that I can see whether a build passed or failed

  Scenario: A pipeline with passing steps succeeds
    Given a running Rustkins controller
    And a job "success-job" with stages:
      | stage  | command          |
      | Build  | echo build-step  |
      | Verify | echo verify-step |
    When I trigger a build of "success-job"
    And I wait for the build to finish
    Then the build status is "success"
    And the build log contains "=== Stage: Build ==="
    And the build log contains "build-step"
    And the build log contains "=== Stage: Verify ==="
    And the build log contains "verify-step"
    And the build log contains "Finished: SUCCESS"

  Scenario: A failing step fails the build and stops later steps
    Given a running Rustkins controller
    And a job "failing-job" with one stage "Check" and commands:
      | command     |
      | echo before |
      | exit 3      |
      | echo after  |
    When I trigger a build of "failing-job"
    And I wait for the build to finish
    Then the build status is "failed"
    And the build log contains "before"
    And the build log does not contain "after"
    And the build log contains "Finished: FAILURE"
    And the build error mentions "Check"

  Scenario: Steps receive build information in the environment
    Given a running Rustkins controller
    And a job "env-job" with stages:
      | stage | command                                                |
      | Info  | echo "job=$RUSTKINS_JOB number=$RUSTKINS_BUILD_NUMBER" |
    When I trigger a build of "env-job"
    And I wait for the build to finish
    Then the build status is "success"
    And the build log contains "job=env-job number=1"
