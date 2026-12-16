Feature: Job management
  As a developer
  I want to manage pipeline jobs through the Rustkins API
  So that I can automate my builds

  Scenario: Create a job and list it
    Given a running Rustkins controller
    When I create a job "demo" with stages:
      | stage | command         |
      | Build | echo build-step |
    Then the response status is 201
    And the job "demo" appears in the job list

  Scenario: Reject a pipeline with no stages
    Given a running Rustkins controller
    When I create a job "broken" with no stages
    Then the response status is 400
    And the error message mentions "at least one stage"

  Scenario: Reject a duplicate job name
    Given a running Rustkins controller
    And a job "demo" with stages:
      | stage | command      |
      | Build | echo build-1 |
    When I create a job "demo" with stages:
      | stage | command      |
      | Build | echo build-2 |
    Then the response status is 409
    And the error message mentions "already exists"

  Scenario: Delete a job
    Given a running Rustkins controller
    And a job "temporary" with stages:
      | stage | command |
      | Build | echo hi |
    When I delete the job "temporary"
    Then the response status is 204
    And requesting the job "temporary" returns 404
