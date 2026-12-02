name: Bug report
description: Report a correctness, crash, or performance problem.
title: "[Bug] "
labels: ["bug"]
body:
  - type: textarea
    id: what-happened
    attributes:
      label: What happened?
      description: Include the SQL, the observed result, and the expected result.
    validations:
      required: true
  - type: textarea
    id: reproduce
    attributes:
      label: Steps to reproduce
      description: The smallest schema and statement that shows the problem.
    validations:
      required: true
  - type: textarea
    id: environment
    attributes:
      label: Environment
      description: kestrel-sql version, Rust version, OS, and database size.
    validations:
      required: true
  - type: textarea
    id: plan
    attributes:
      label: EXPLAIN output
      description: Paste EXPLAIN or EXPLAIN ANALYZE when the problem is a plan.
  - type: checkboxes
    id: checks
    attributes:
      label: Checks
      options:
        - label: I searched the existing issues.
          required: true
        - label: This is not a security vulnerability. Security reports go to SECURITY.md.
          required: true
