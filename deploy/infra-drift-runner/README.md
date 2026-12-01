# Run Infra checks in your AWS account

1. Ask your workspace admin to create a shared Infra runner for the stack IDs you want to check. Save its worker token in AWS Secrets Manager.
2. Build the runner image with your approved Terraform, OpenTofu, or Terragrunt binaries. Place the binaries in `bin/` and the runner settings and backend files in `config/`. Pin the image by digest.
3. Deploy [the CloudFormation template](cloudformation.yml) or use this directory as a Terraform module. Give it private subnets and an outbound HTTPS prefix list for your CloudThinker server, Git host, approved provider registries, and AWS endpoints.
4. Open **Review → Infra**, choose your stack, and select **Check now**.

The task role can read the state objects you name. Add the state bucket and its KMS key. Use the execution role to pull the image and read the worker token. Use your existing pipeline to apply changes.

## Create the worker

As a workspace admin, send a request to `POST /api/v1/workspaces/{workspace_id}/executor-targets`. Set `shared` to `true` and include the stack IDs under `infra_stack_ids`.

Exchange the registration reference for a worker token and save it in AWS Secrets Manager. Replace the token before it expires, then redeploy the ECS service.

## Pin each stack

Save the settings as `config/drift-runner.json`. Use the stack ID from Infra. Set `branch` to the repository's default branch and `root` to the Terraform folder.

```json
{
  "modules": {
    "git_hosts": ["git.example.com"],
    "registry_hosts": ["registry.terraform.io"],
    "download_hosts": ["api.github.com", "codeload.github.com"]
  },
  "stacks": {
    "e6a11ed3-c1c1-4834-a265-8fca5263b30a": {
      "repo_url": "https://git.example.com/infra/network.git",
      "branch": "main",
      "root": "network",
      "backend_config": "/etc/cloudthinker/network.s3.hcl",
      "pipeline_role_arn": "arn:aws:iam::123456789012:role/terraform-pipeline",
      "binary": {
        "tool": "terraform",
        "path": "/opt/cloudthinker/bin/terraform",
        "version": "1.13.5",
        "sha256": "<verified SHA-256 of the executable>"
      },
      "providers": ["registry.terraform.io/hashicorp/aws"]
    }
  }
}
```

Put `bucket`, `key`, and `region` in the backend file. Set `workspace` on the stack to use a named Terraform workspace. Match the bucket, region, and full object key saved in Infra. Commit `.terraform.lock.hcl` for the stack and each Terragrunt dependency. Name each allowed provider. Set remote Git module sources to a full commit SHA and registry modules to an exact version. For Terragrunt, add an `engine` binary entry for Terraform or OpenTofu. Use `dependency_backends` to map each dependency's repository folder to its backend file.

List the Git hosts, registries, and download hosts the runner can contact. Add these hosts to your network policy.

For private Git modules, add a read-only deploy key to the Git project. Use an SSH module URL and set `modules.ssh.known_hosts` to the verified host-key file. Put the private key in AWS Secrets Manager and supply `GitDeployKeySecretArn`. Keep the private key out of the image.

For a private stack repository over HTTPS, set `git_config` to a local configuration with a read-only credential helper.

## Stop checks

Revoke the worker token in CloudThinker, then remove the AWS service. Leave your state bucket and pipeline in place.

## Send a plan from CI

Pin the CloudThinker CLI build in your pipeline. Run this after Terraform saves the plan, then upload the cleaned file to Infra.

```bash
terraform show -json plan.tfplan | cloudthinker infra strip-plan > infra-plan.json
```

For an HCP Terraform run task, set `TFC_TOKEN` to the token from the task. Pass the plan ID from its plan URL to `cloudthinker infra fetch-plan --plan`.

The fetch command also accepts `--run` or `--assessment`. HCP Terraform documents workspace-admin access for direct raw downloads. If your token cannot read the plan, upload a cleaned plan from your pipeline. [Run plans](https://developer.hashicorp.com/terraform/cloud-docs/api-docs/plans) · [Health assessments](https://developer.hashicorp.com/terraform/cloud-docs/api-docs/assessment-results)
